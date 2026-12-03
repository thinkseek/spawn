/**
 * Home's old client-side aggregation, kept only as the contract of the
 * owner-protected gate scenarios that still import it through
 * web/src/home.ts: rsi/scenarios/056.sh (needsYou), 099.sh (missionsToday,
 * quietText, noWorkText) and the nightly 051, 057, 058, 064, 069, 070, 071,
 * 073, 078 and 080 (needsYou, latestNotes, allNotes, missionsToday,
 * openAlertsLine). No page module imports it: Home reads `GET /api/home`
 * (crates/spawn-cli/src/serve/home.rs), which computes all of this on the
 * server. Delete this file and its re-export in home.ts once the owner
 * ports those scenarios to `/api/home`.
 */

import type { Alert } from "./api";
import type { Attention, AttentionItem } from "./attention";
import { itemSince, questionSummary, supervisorAsks } from "./attention.ts";
import type { FleetAgent, FleetHealth } from "./fleet";
import type { Locale } from "./i18n.ts";
import type { Mission, Missions, MissionTask } from "./missions";
import { TODAY_MS, ageText, alertTitle, conflictText, escalationTitle, haltWords, oneLine } from "./home.ts";
import { isOpenTask, missionClass, missionName, taskStateLabel } from "./ordering.ts";

const NOTE_FRESH_MS = 6 * 3_600_000;
const NOTES_SHOWN = 2;
const HOLD_SOON_MS = 30 * 60_000;

/** An open alert about a session that has ended is moot: there is nothing
 * left to act on (the stuck agent is gone). It is never in the top band nor
 * in "Needs you", and it is not counted. Unknown sessions (no fleet yet, or
 * a subject that is not a session) are not guessed moot. */
export function alertMoot(alert: Pick<Alert, "kind" | "subject">, agents: readonly FleetAgent[] | null): boolean {
  if (alert.kind !== "agent_stuck" || !agents) return false;
  const agent = agents.find((entry) => entry.session_id === alert.subject);
  return agent !== undefined && !agent.live;
}

/** The open alerts that still apply. */
export function liveAlerts(alerts: readonly Alert[] | null, agents: readonly FleetAgent[] | null): Alert[] {
  return (alerts ?? []).filter((alert) => alert.state === "open" && !alertMoot(alert, agents));
}

/** A stuck alert whose score is stale: the live session was judged again
 * after the alert fired, and that judgement carries no `stuck` score (the
 * model judge did not answer, so the rules judged it), so nothing has
 * scored it since. The alert stays open on the old score (the server clears
 * it only on a score under 0.5 or the session's end); the page says so and
 * does not ask the owner to act on it. Activity after the alert is not the
 * test: a stuck agent loops, so it keeps acting. Returns the session's
 * agent, or null when the alert is not stale. */
export function alertStale(
  alert: Pick<Alert, "kind" | "subject" | "fired_at_ms">,
  agents: readonly FleetAgent[] | null,
): FleetAgent | null {
  if (alert.kind !== "agent_stuck" || !agents) return null;
  const agent = agents.find((entry) => entry.session_id === alert.subject);
  if (!agent || !agent.live || agent.judged_at_ms === null) return null;
  if (agent.judged_at_ms <= alert.fired_at_ms) return null;
  return agent.judgement && agent.judgement.stuck === null ? agent : null;
}

/** `act`: the owner has something to do; `know`: worth knowing, nothing
 * to do yet. */
export type NeedTone = "act" | "know";

export interface NeedItem {
  key: string;
  tone: NeedTone;
  /** Alert `kind` when `key` comes from `/api/alerts` (`alert:*`). */
  alertKind?: string | null;
  /** What it is, in a few words. */
  title: string;
  /** One line of detail, or null. */
  detail: string | null;
  /** The whole text when `detail` shortens it; shown on expand. */
  full?: string | null;
  since_ms: number | null;
  /** The command that acts on it, to copy. */
  command: string | null;
  /** A halted mission's resume from the page (`POST
   * /api/missions/<id>/resume`): the mission and the halt it resumes
   * (its `mission.halted` event), so a page not refreshed resumes no other. */
  resume?: { mission: number; halt: number } | null;
  /** The session whose page answers it (a question, an escalated agent). */
  session: string | null;
  /** An alert's judgement verb (objective 092), named beside it: `spawn
   * alert judge <key> false|stale|duplicate`, for one that should not have
   * been raised. */
  judge?: string | null;
}

/** The owner's verb for an alert that should not have been raised. */
export function judgeCommand(key: string): string {
  return `spawn alert judge ${key} false|stale|duplicate`;
}

export interface NeedsInput {
  attention: Attention | null;
  missions: Missions | null;
  alerts: readonly Alert[] | null;
  agents: readonly FleetAgent[] | null;
  health: FleetHealth | null;
  /** Always-on agents expected and not running (ordering.missingAlwaysOn). */
  missingAlwaysOn: number;
  now: number;
  /** Copy language; defaults to `"en"` so existing headless tests stay stable. */
  locale?: Locale;
  /** An agent's one name by its session id (agentName), for an alert whose
   * subject is a session; null keeps the subject as it is. */
  nameOf?: (session: string) => string | null;
}

const GIB = 1024 ** 3;

function gib(bytes: number): string {
  return `${(bytes / GIB).toFixed(bytes < 10 * GIB ? 1 : 0)} GiB`;
}

function escalation(item: AttentionItem, told: boolean, locale: Locale = "en"): NeedItem {
  const short = oneLine(item.line, locale);
  const full = told
    ? locale === "zh"
      ? `${item.line}（已通知主控）`
      : `${item.line} (the supervisor was told)`
    : item.line;
  return {
    key: `attention:${item.tag}:${item.session_id}`,
    // Told items went to the supervisor and are unresolved: worth knowing;
    // an untold one is the owner's to look at now.
    tone: told ? "know" : "act",
    title: escalationTitle(item.why, locale),
    detail: told
      ? locale === "zh"
        ? `${short} · 已通知主控`
        : `${short} · the supervisor was told`
      : short,
    full: full !== short ? full : null,
    since_ms: itemSince(item),
    command: null,
    session: item.agent_id ? item.session_id : null,
  };
}

/** An owner landing's `validator_defect` alerts from before objective 056,
 * one per mission (evidence `owner` and `mission`, no `source`), folded by
 * landing and scenario (evidence `event_id`, `scenario`): the first alert of
 * each group maps to the missions it names together (`mission #4, mission
 * #7`), every other to null (said by the first). Alerts of one source
 * (objective 056) and a task's own are not in the map. */
export function foldedDefects(alerts: readonly Alert[]): Map<string, string | null> {
  const groups = new Map<string, Alert[]>();
  for (const alert of alerts) {
    if (alert.kind !== "validator_defect") continue;
    const evidence = (alert.evidence ?? {}) as Record<string, unknown>;
    if (evidence.owner !== true || typeof evidence.mission !== "number" || "source" in evidence) continue;
    const group = `${String(evidence.event_id)}\u0000${String(evidence.scenario)}`;
    groups.set(group, [...(groups.get(group) ?? []), alert]);
  }
  const folded = new Map<string, string | null>();
  for (const group of groups.values()) {
    if (group.length < 2) continue;
    const named = group
      .map((alert) => (alert.evidence as { mission: number }).mission)
      .sort((left, right) => left - right)
      .map((mission) => `mission #${mission}`)
      .join(", ");
    group.forEach((alert, index) => folded.set(alert.key, index === 0 ? named : null));
  }
  return folded;
}

/** An alert's words as of `now`. A `mission_idle` alert's text says how
 * long the mission had been without work when it fired; said from its
 * evidence's `since_ms`, it says how long as of now (objective 071). Any
 * other alert, or one without a numeric `since_ms`, keeps its text. */
export function alertWords(
  alert: Pick<Alert, "kind" | "subject" | "text" | "evidence">,
  now: number,
  locale: Locale = "en",
): string {
  if (alert.kind !== "mission_idle") return alert.text;
  const since = (alert.evidence as { since_ms?: unknown } | null)?.since_ms;
  if (typeof since !== "number" || !Number.isFinite(since)) return alert.text;
  if (locale === "zh") {
    return `${alert.subject} 距上个任务结束已空闲 ${ageText(now - since, "zh")}：其目标待办中暂无可分配任务`;
  }
  return `${alert.subject} has had no task in work for ${ageText(now - since)} since its last task ended: its objective backlog has nothing open to assign`;
}

/** A row's words on the Alerts page as of `now`: an open alert's are
 * `alertWords`; a cleared or notice one keeps its stored text (its mission is
 * no longer without work, so its time does not count on; objective 080). */
export function alertRowWords(
  alert: Pick<Alert, "kind" | "subject" | "text" | "evidence" | "state">,
  now: number,
  locale: Locale = "en",
): string {
  return alert.state === "open" ? alertWords(alert, now, locale) : alert.text;
}

/** The open-alerts banner's line on every page but Home: how many, the
 * newest one's (by `fired_at_ms`) words as of `now`, and when it fired; null
 * for none (objective 080). */
export function openAlertsLine(
  alerts: readonly Pick<Alert, "kind" | "subject" | "text" | "evidence" | "fired_at_ms">[],
  now: number,
): { count: number; text: string; fired_at_ms: number } | null {
  if (alerts.length === 0) return null;
  const newest = alerts.reduce((latest, alert) => (alert.fired_at_ms > latest.fired_at_ms ? alert : latest));
  return { count: alerts.length, text: alertWords(newest, now), fired_at_ms: newest.fired_at_ms };
}

/** Every item that needs the owner, actions first, oldest first within. */
export function needsYou(input: NeedsInput): NeedItem[] {
  const locale: Locale = input.locale ?? "en";
  const items: NeedItem[] = [];
  const { attention, missions, health } = input;
  const supervisor = attention?.supervisor ?? null;
  const question = supervisorAsks(attention, input.agents);
  if (supervisor && question) {
    const summary = questionSummary(question);
    items.push({
      key: "question",
      tone: "act",
      title: locale === "zh" ? "主控 Agent 向你提问" : "The supervisor asks you",
      detail: summary.text,
      since_ms: question.asked_at_ms,
      command: null,
      session: supervisor.session_id,
    });
  }
  for (const item of attention?.pending ?? []) items.push(escalation(item, false, locale));
  for (const item of attention?.told ?? []) items.push(escalation(item, true, locale));

  const halted = new Set<number>();
  for (const mission of missions?.missions ?? []) {
    if (!mission.halted || mission.id === null) continue;
    halted.add(mission.id);
    // normalizeMissions read the halt: null without an event to resume.
    const halt = mission.halt ?? null;
    const words = haltWords(mission.halted, halt?.gone ?? null, locale);
    items.push({
      key: `halted:${mission.id}`,
      tone: "act",
      title:
        locale === "zh"
          ? `任务 #${mission.id} ${missionName(mission)} 已阻断`
          : `Mission #${mission.id} ${missionName(mission)} is halted`,
      detail: words.detail,
      full: words.full,
      since_ms: halt?.at_ms ?? mission.updated_at_ms,
      command: `spawn mission resume --id ${mission.id}`,
      resume: halt ? { mission: mission.id, halt: halt.event } : null,
      session: null,
    });
  }
  for (const hold of missions?.holds ?? attention?.holds ?? []) {
    const left = hold.expires_ms === null ? null : hold.expires_ms - input.now;
    const soon = left !== null && left <= HOLD_SOON_MS;
    if (!soon && hold.waiting.length === 0) continue;
    const waiting = hold.waiting.length;
    items.push({
      key: `hold:${hold.hold}`,
      tone: "act",
      title:
        locale === "zh"
          ? `源码锁定${left !== null ? (left <= 0 ? "，已过期" : `，${Math.ceil(left / 60_000)} 分钟后过期`) : ""}`
          : `Source held${left !== null ? `, ${left <= 0 ? "expired" : `expires in ${Math.ceil(left / 60_000)} min`}` : ""}`,
      detail:
        locale === "zh"
          ? `${hold.source}${waiting ? ` · ${waiting} 个任务等待中` : ""}${hold.reason ? ` · ${hold.reason}` : ""}`
          : `${hold.source}${waiting ? ` · ${waiting} task${waiting === 1 ? "" : "s"} waiting` : ""}${hold.reason ? ` · ${hold.reason}` : ""}`,
      since_ms: hold.held_at_ms,
      command: `spawn mission release --source ${hold.source}`,
      session: null,
    });
  }
  const live = liveAlerts(input.alerts, input.agents);
  const folded = foldedDefects(live);
  for (const alert of live) {
    // A halted mission is said once, with its command.
    if (alert.kind === "mission_halted" && [...halted].some((id) => alert.subject === `mission #${id}`)) continue;
    // An owner landing's validator alerts from before they were one per
    // source (one per mission) are one item, naming every mission.
    const fold = folded.get(alert.key);
    if (fold === null) continue;
    const named = input.nameOf?.(alert.subject) ?? null;
    const stale = alertStale(alert, input.agents);
    const evidence = alert.evidence as { stuck?: unknown; command?: unknown; withdraw?: unknown } | null;
    const score = evidence?.stuck;
    // The one command that acts on it, when the alert step named one (a
    // stuck worker's `spawn task restart --id <task>`; an owner's landing
    // request waiting for its verdict, the `spawn mission push --withdraw
    // <request>` that ends it).
    const namedCommand = alert.kind === "owner_request_waiting" ? evidence?.withdraw : evidence?.command;
    const command = typeof namedCommand === "string" ? namedCommand : null;
    items.push({
      key: `alert:${alert.key}`,
      tone: stale ? "know" : "act",
      alertKind: alert.kind,
      title:
        fold !== undefined
          ? alertTitle({ kind: alert.kind, subject: fold }, null, locale)
          : alertTitle(alert, named, locale),
      detail: stale
        ? locale === "zh"
          ? `${ageText(input.now - alert.fired_at_ms, "zh")}前卡住评分${typeof score === "number" ? ` ${score.toFixed(2)}` : ""}；最近评审（${ageText(input.now - (stale.judged_at_ms ?? input.now), "zh")}前）未返回评分${stale.judgement?.reason ? `：${stale.judgement.reason}` : ""}`
          : `scored stuck${typeof score === "number" ? ` ${score.toFixed(2)}` : ""} ${ageText(input.now - alert.fired_at_ms)} ago; not scored since (its latest judgement, ${ageText(input.now - (stale.judged_at_ms ?? input.now))} ago, has no score${stale.judgement?.reason ? `: ${stale.judgement.reason}` : ""})`
        : alertWords(alert, input.now, locale),
      since_ms: alert.fired_at_ms,
      command,
      // A session's alert opens that agent's page.
      session: named !== null ? alert.subject : null,
      // A folded owner's validator item stands for several alerts: no one
      // key to judge. An alert the owner already judged carries a non-blank
      // verdict and is evidence-only: no judge command is offered again
      // (R2 P1-5).
      judge:
        fold === undefined && !(alert.verdict && alert.verdict.trim() !== "")
          ? judgeCommand(alert.key)
          : null,
    });
  }

  if (input.missingAlwaysOn > 0) {
    items.push({
      key: "liveness",
      tone: "know",
      title:
        locale === "zh"
          ? `${input.missingAlwaysOn} 个常驻 Agent 未运行`
          : `${input.missingAlwaysOn} always-on agent${input.missingAlwaysOn === 1 ? " is" : "s are"} not running`,
      detail:
        locale === "zh"
          ? "主控正在尝试重启；恢复前暂显示在此。"
          : "The supervisor restarts them; it is said here until they are back.",
      since_ms: null,
      command: null,
      session: null,
    });
  }
  for (const place of health?.disk ?? []) {
    if (place.free_bytes === null || place.free_bytes >= place.warn_bytes) continue;
    items.push({
      key: `disk:${place.label}`,
      tone: "know",
      title:
        locale === "zh"
          ? `磁盘 ${place.label}：剩余 ${gib(place.free_bytes)}`
          : `Disk ${place.label}: ${gib(place.free_bytes)} free`,
      detail:
        locale === "zh"
          ? `低于告警阈值（${gib(place.warn_bytes)}）；低于 ${gib(place.floor_bytes)} 将暂停新执行`
          : `under its warning (${gib(place.warn_bytes)}); no execution starts under ${gib(place.floor_bytes)}`,
      since_ms: null,
      command: null,
      session: null,
    });
  }
  const memory = health?.memory ?? null;
  if (memory && memory.available_bytes !== null && memory.available_bytes < memory.warn_bytes) {
    items.push({
      key: "memory",
      tone: "know",
      title:
        locale === "zh"
          ? `可用内存：${gib(memory.available_bytes)}`
          : `Memory: ${gib(memory.available_bytes)} available`,
      detail:
        locale === "zh"
          ? `低于告警阈值（${gib(memory.warn_bytes)}）`
          : `under its warning (${gib(memory.warn_bytes)})`,
      since_ms: null,
      command: null,
      session: null,
    });
  }
  for (const [index, warning] of (attention?.warnings ?? []).entries()) {
    items.push({
      key: `warning:${index}`,
      tone: "know",
      title: locale === "zh" ? "调度器视图不完整" : "The dispatcher's view is incomplete",
      detail: warning,
      since_ms: null,
      command: null,
      session: null,
    });
  }
  const rank = (item: NeedItem) => (item.tone === "act" ? 0 : 1);
  return items
    .map((item, order) => ({ item, order }))
    .sort((left, right) => {
      const byTone = rank(left.item) - rank(right.item);
      if (byTone !== 0) return byTone;
      const a = left.item.since_ms;
      const b = right.item.since_ms;
      if (a !== null && b !== null && a !== b) return a - b;
      return left.order - right.order;
    })
    .map(({ item }) => item);
}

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

