// Home's words: the presentation helpers the page and the agent pages say
// things with. Every figure on Home is the server's (`GET /api/home`,
// homeModel.ts); what is left here only words what it is given: an age,
// an escalation's line, a halt, an alert's title, a task's state, and an
// agent's one name across the sidebar, the agent page and the trace.
//
// Pure: its runtime imports (agentStatus.ts, ordering.ts) are pure too, so
// `node --test` loads it as it is (web/test/home.test.ts).

import type { Alert } from "./api";
import type { Activity, FleetAgent } from "./fleet";
import { statusWords } from "./agentStatus.ts";
import type { Locale } from "./i18n.ts";
import type { FleetContext, TaskRef } from "./ordering";
import { heldTask, residentName } from "./ordering.ts";

/** "Today" on the home page: the last 24 hours (the lead's default). */
export const TODAY_MS = 24 * 3_600_000;

/** "5 h", "52 min": an age in the words a line can hold. */
export function ageText(ms: number, locale: Locale = "en"): string {
  const minutes = Math.max(0, Math.round(ms / 60_000));
  if (minutes < 60) return locale === "zh" ? `${minutes} 分钟` : `${minutes} min`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return locale === "zh" ? `${hours} 小时` : `${hours} h`;
  const days = Math.round(hours / 24);
  return locale === "zh" ? `${days} 天` : `${days} d`;
}

/** A dispatcher stall line ("task #221 (mission #6) has not moved from
 * step judgement for 1h31m (bound 1h00m): …") in one line: "T221 waiting
 * for its judgement 1h31m (bound 1h)". */
const STALL_LINE = /^task #(\d+)(?: \(mission #\d+\))? has not moved from step ([\w ]+?) for (\S+) \(bound (\S+)\)/;

function shortDuration(text: string): string {
  return text.replace(/(\d+h)00m$/, "$1").replace(/^0h(\d+m)$/, "$1");
}

/** An escalation's line in one line: a stall in words, else its first
 * clause (up to the first ": "), else the line. */
export function oneLine(line: string, locale: Locale = "en"): string {
  const stall = STALL_LINE.exec(line);
  if (stall) {
    const [, task, step, waited, bound] = stall;
    if (locale === "zh") {
      return `T${task} 在 ${step} 阶段等待 ${shortDuration(waited)}（上限 ${shortDuration(bound)}）`;
    }
    return `T${task} waiting for its ${step} ${shortDuration(waited)} (bound ${shortDuration(bound)})`;
  }
  const clause = line.indexOf(": ");
  return clause > 0 && clause < line.length - 2 ? line.slice(0, clause) : line;
}

const ESCALATION_WHY_ZH: Record<string, string> = {
  attention: "需要人工关注",
  stalled: "执行停滞",
  blocked: "已阻塞",
  conflict: "存在冲突",
  failed: "执行失败",
  waiting: "等待响应",
};

export function escalationTitle(why: string, locale: Locale): string {
  if (locale === "zh") {
    const key = why.trim().toLowerCase();
    return ESCALATION_WHY_ZH[key] ?? why;
  }
  return why.charAt(0).toUpperCase() + why.slice(1);
}

/** Scenario names a halted mission's item names in its line; the rest are
 * counted ("and N more") and named in full on expand. */
export const GONE_SHOWN = 5;

/** A halt's line: the reason, then, when scenarios are gone, at most
 * GONE_SHOWN of their names and "and N more" for the rest; `full` names
 * them all when the line does not. */
export function haltWords(
  reason: string,
  gone: readonly string[] | null,
  locale: Locale = "en",
): { detail: string; full: string | null } {
  if (!gone || gone.length === 0) return { detail: reason, full: null };
  const shown = gone.slice(0, GONE_SHOWN).join(", ");
  const rest = gone.length - GONE_SHOWN;
  if (locale === "zh") {
    const detail = `${reason}；缺失场景：${shown}${rest > 0 ? ` 等其余 ${rest} 项` : ""}`;
    return { detail, full: rest > 0 ? `${reason}；缺失场景：${gone.join(", ")}` : null };
  }
  const detail = `${reason}; gone: ${shown}${rest > 0 ? ` and ${rest} more` : ""}`;
  return { detail, full: rest > 0 ? `${reason}; gone: ${gone.join(", ")}` : null };
}

const ALERT_TITLES: Record<string, string> = {
  agent_stuck: "An agent looks stuck",
  judge_down: "The model judge answers no call",
  load_high: "This host is overloaded",
  integrator_down: "The integrator is down",
  controller_behind: "A landing waits for its deploy",
  deploy_failed: "A deploy failed",
  mission_halted: "A mission is halted",
  node_lost: "A node does not answer",
  task_undelivered: "A task was never delivered",
  task_stalled: "A delivered task looks stalled",
  task_revise_stalled: "A rework task is stuck in revision",
  task_gate_wait_stalled: "A reported task waits too long for its gate",
  admission_wait: "Work waits for room",
  backup_stale: "A backup is late",
  source_away: "A mission's source is not a directory on this host",
  validator_defect: "A validator fails on main too",
  task_parked: "A task is parked: load-sensitive twice",
  mission_idle: "A mission has no work",
  message_not_taken: "A message was not taken",
  owner_request_waiting: "An owner's landing waits for its verdict",
  guardrail_out_of_range: "A guardrail is out of its range",
  drill_failed: "A restore drill failed",
  server_error: "A server error was recorded",
  source_main_red: "A source main is red on a gate scenario",
  host_fault_streak: "A mission keeps getting host-fault verdicts",
  remote_agent_dead_letter: "A remote agent job is dead-lettered",
  remote_agent_unreported: "A remote agent's report was refused",
  remote_queue_admission_blocked: "A queued remote agent job cannot be admitted",
  rewrite_refused: "A history rewrite was refused",
  feature_map_sync_stuck: "A mission's feature map sync is stuck",
  frontier_planner_stuck: "A mission's frontier planner is stuck",
  code_bloat: "Code bloat semantic audit flagged",
};

const ALERT_TITLES_ZH: Record<string, string> = {
  agent_stuck: "Agent 疑似卡住",
  load_high: "本机负载过高",
  judge_down: "模型评审无响应",
  integrator_down: "集成器离线",
  controller_behind: "合入等待部署同步",
  deploy_failed: "部署失败",
  mission_halted: "任务已阻断",
  node_lost: "节点失联无响应",
  task_undelivered: "任务未成功下发",
  task_stalled: "已下发任务疑似停滞",
  task_revise_stalled: "返工任务停滞在修订阶段",
  task_gate_wait_stalled: "已提交任务长时间等待门禁",
  admission_wait: "任务排队等待准入空间",
  backup_stale: "备份已延迟",
  source_away: "任务源码目录在本机不可用",
  validator_defect: "main 分支验证器同样失败",
  task_parked: "任务因负载敏感两次被搁置",
  mission_idle: "任务线当前无待办作业",
  message_not_taken: "消息未被 Agent 接收",
  owner_request_waiting: "Owner 合入请求等待裁决",
  guardrail_out_of_range: "护栏指标超出阈值",
  drill_failed: "恢复演练失败",
  server_error: "已记录服务器错误",
  source_main_red: "源码 main 在门禁场景上为红",
  host_fault_streak: "任务线连续收到宿主故障裁决",
  remote_agent_dead_letter: "远端代理作业进入死信",
  remote_agent_unreported: "远端代理提交被拒绝",
  remote_queue_admission_blocked: "远端代理排队受阻",
  rewrite_refused: "历史改写被拒绝",
  feature_map_sync_stuck: "任务线能力地图自动同步受阻",
  frontier_planner_stuck: "任务线前沿规划器受阻",
  code_bloat: "代码肥语义巡检发现问题",
};

/** A message not taken whose evidence says Spawn has read no line of the
 * transcript since it was typed (`read_since_typed` 0, the Bridge's own
 * record): whether the agent took it is unknown, so the title does not say
 * it was not taken (S17). */
const UNREAD_TITLE = "Spawn has read nothing of a transcript since a message was typed";
const UNREAD_TITLE_ZH = "输入消息后尚未读取到会话日志";

export function alertTitle(
  alert: Pick<Alert, "kind" | "subject"> & Partial<Pick<Alert, "evidence">>,
  named: string | null = null,
  locale: Locale = "en",
): string {
  const evidence = (alert.evidence ?? null) as { read_since_typed?: unknown } | null;
  const unread = alert.kind === "message_not_taken" && evidence?.read_since_typed === 0;
  const title =
    locale === "zh"
      ? unread
        ? UNREAD_TITLE_ZH
        : (ALERT_TITLES_ZH[alert.kind] ?? ALERT_TITLES[alert.kind] ?? alert.kind.replaceAll("_", " "))
      : unread
        ? UNREAD_TITLE
        : (ALERT_TITLES[alert.kind] ?? alert.kind.replaceAll("_", " "));
  return `${title} · ${named ?? alert.subject}`;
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

// ---------------------------------------------------------------------------
// Agents' names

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

/** An id as the shortest name it holds, for a row that has no task to name it
 * by: `agent_` / `session_` dropped, `_` and `-` read as spaces, and a hex run
 * of eight or more dropped (an address, not a word —
 * `agent_term_n252_agent-e645f_2e5c874c4dfd8834` is `term n252 agent e645f`).
 * An id that is nothing but such a run keeps it, so a row is never nameless.
 * The raw id stays on the row's tooltip. */
export function shortAgentId(id: string): string {
  const bare = id.replace(/^(?:agent|session)_/, "");
  const words = bare.split(/[_-]/).filter((word) => word !== "" && !/^[0-9a-f]{8,}$/i.test(word));
  return (words.length > 0 ? words : bare.split(/[_-]/).filter(Boolean)).join(" ");
}

/** The open tool call in one line: `Bash · cargo test -p spawn-cli`, or the
 * tool alone when its call carries no summary; null when no tool is open. */
export function currentToolText(activity: Activity): string | null {
  if (!activity.current_tool) return null;
  const summary = activity.current_tool_summary;
  return summary ? `${activity.current_tool} · ${summary}` : activity.current_tool;
}

/** What an agent is doing, in words: while it works, its open tool or its
 * background job; else its task's step, when its task moved past its
 * hands; else its status (agentStatus.ts `statusWords`), never the judge's
 * state. */
export function doingWords(agent: FleetAgent, task: TaskRef | null, locale: Locale = "en"): string {
  const zh = locale === "zh";
  const activity = agent.activity;
  if (agent.status?.kind === "working") {
    const tool = currentToolText(activity);
    if (tool) return zh ? `运行 ${tool}` : `running ${tool}`;
    const job = activity.jobs[0];
    if (job) return zh ? `等待后台 ${job.kind} 任务` : `waiting on its background ${job.kind} job`;
  }
  if (task && task.state !== "assigned" && task.state !== "delivered" && agent.status?.kind !== "working") {
    return taskLabelText(task.label, locale);
  }
  return statusWords(agent.status, locale).label;
}

// The owner-protected gate scenarios (rsi/scenarios 056, 099 and nightly
// ones) still import Home's old client aggregation from this module; the
// page does not (it reads `GET /api/home`). See homeLegacy.ts.
export {
  allNotes,
  latestNotes,
  missionsToday,
  needsYou,
  noWorkText,
  openAlertsLine,
  quietText,
} from "./homeLegacy.ts";
