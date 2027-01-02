// Presentation helpers for Home and agent pages (pure).
import type { Alert } from "./api";
import type { Activity, FleetAgent } from "./fleet";
import { statusWords } from "./agentStatus.ts";
import type { Locale } from "./i18n.ts";
import type { FleetContext, TaskRef } from "./ordering";
import { heldTask, localizeHaltReason, residentName } from "./ordering.ts";

export { localizeHaltReason };

export const TODAY_MS = 24 * 3_600_000;
export const GONE_SHOWN = 5;

// ---------------------------------------------------------------------------
// HomeView models (objective 120): what HomeView renders from, made pure.

/** `act`: the owner has something to do; `know`: worth knowing, nothing to do yet. */
export type NeedTone = "act" | "know";

export interface NeedItem {
  key: string;
  tone: NeedTone;
  title: string;
  detail: string | null;
  full?: string | null;
  since_ms: number | null;
  command: string | null;
  resume?: { mission: number; halt: number } | null;
  session: string | null;
  judge?: string | null;
}

/** What "Needs you" holds, in words. */
export function needsSummary(items: readonly NeedItem[]): string {
  const act = items.filter((item) => item.tone === "act").length;
  const know = items.length - act;
  if (items.length === 0) return "Nothing needs you";
  return [act > 0 ? `${act} to act on` : null, know > 0 ? `${know} to know` : null]
    .filter(Boolean)
    .join(" · ");
}

export interface InFlight {
  task_id: number | null;
  title: string | null;
  state: string;
  since_ms: number | null;
  conflicts: number;
  earlierConflicts: number;
  conflictText: string | null;
}

export interface MissionRow {
  id: number | null;
  name: string;
  halted: string | null;
  paused: boolean;
  inFlight: InFlight[];
  landedToday: number;
  lastRejection: { task_id: number | null; verdict: string; reason: string | null; at_ms: number } | null;
}

export interface MissionsToday {
  rows: MissionRow[];
  quiet: Array<{ id: number | null; name: string; idle_ms: number | null; paused?: boolean }>;
  closed: number;
}

export interface WorkingAgent {
  session_id: string;
  name: string;
  task: string | null;
  doing: string;
  since_ms: number | null;
}

export interface AgentsNow {
  working: WorkingAgent[];
  idle: Array<{ session_id: string; name: string; since_ms: number | null }>;
}

export interface NotesShown {
  shown: Array<{ text: string; at_ms: number; taskStates: string }>;
  more: number;
  earlier: number;
  settled: number;
}

export interface NoteRow {
  text: string;
  at_ms: number;
  settled: boolean;
  tasks: string;
  current: boolean;
}

export type DigestKind = "landed" | "sent back" | "stopped" | "moved" | "mission" | "alert";

export interface DigestEntry {
  at_ms: number;
  kind: DigestKind | string;
  text: string;
}

export interface DigestBand {
  label: string;
  entries: DigestEntry[];
}

export interface Digest {
  since_ms: number;
  away: boolean;
  landed: number;
  sentBack: number;
  alerts: number;
  entries: DigestEntry[];
  bands: DigestBand[];
}

export function ageText(ms: number, locale: Locale = "en"): string {
  const zh = locale === "zh";
  const minutes = Math.max(0, Math.round(ms / 60_000));
  if (minutes < 60) return zh ? `${minutes} 分钟` : `${minutes} min`;
  const hours = Math.round(minutes / 60);
  if (hours < 48) return zh ? `${hours} 小时` : `${hours} h`;
  const days = Math.round(hours / 24);
  return zh ? `${days} 天` : `${days} d`;
}

const STALL_LINE =
  /^task #(\d+)(?: \(mission #\d+\))? has not moved from step ([\w ]+?) for (\S+) \(bound (\S+)\)/;
const shortDuration = (t: string): string =>
  t.replace(/(\d+h)00m$/, "$1").replace(/^0h(\d+m)$/, "$1");

export function oneLine(line: string, locale: Locale = "en"): string {
  const stall = STALL_LINE.exec(line);
  if (stall) {
    const [, task, step, waited, bound] = stall;
    const w = shortDuration(waited);
    const b = shortDuration(bound);
    return locale === "zh"
      ? `T${task} 在 ${step} 阶段等待 ${w}（上限 ${b}）`
      : `T${task} waiting for its ${step} ${w} (bound ${b})`;
  }
  const clause = line.indexOf(": ");
  return clause > 0 && clause < line.length - 2 ? line.slice(0, clause) : line;
}

const UNDELIVERED_PREFIX = "a human's message could not be delivered (";
const HUMAN_TOLD_PREFIX = "a human told it:";

export function humanizeEscalationLine(line: string, locale: Locale = "en"): string {
  const trimmed = line.trim();
  const lower = trimmed.toLowerCase();
  if (lower.startsWith(UNDELIVERED_PREFIX)) {
    let depth = 1;
    let end = -1;
    for (let i = UNDELIVERED_PREFIX.length; i < trimmed.length; i++) {
      if (trimmed[i] === "(") depth++;
      else if (trimmed[i] === ")" && --depth === 0) {
        end = i;
        break;
      }
    }
    const reason = end > 0 ? trimmed.slice(UNDELIVERED_PREFIX.length, end).trim() : "";
    const text = end > 0 ? trimmed.slice(end + 1).replace(/^:\s*/, "").trim() : "";
    const notReady = /pane|ready|expired|busy/i.test(reason);
    if (locale === "zh") {
      const head = notReady
        ? "上次发送给该代理的消息因终端未就绪未能送达"
        : "上次发送给该代理的消息未能送达";
      return text ? `${head}：${text}` : head;
    }
    const head = notReady
      ? "Previous message could not be delivered (terminal not ready)"
      : "Previous message could not be delivered";
    return text ? `${head}: ${text}` : head;
  }
  if (lower.startsWith(HUMAN_TOLD_PREFIX)) {
    const text = trimmed.slice(HUMAN_TOLD_PREFIX.length).trim();
    if (locale === "zh") return text ? `已向该代理发送消息：${text}` : "已向该代理发送消息";
    return text ? `Message sent to agent: ${text}` : "Message sent to agent";
  }
  return line;
}

const ESCALATION_WHY_ZH: Record<string, string> = {
  attention: "需要你关注",
  stalled: "执行停滞",
  blocked: "已阻塞",
  conflict: "存在冲突",
  failed: "执行失败",
  waiting: "等待响应",
  "human message": "消息投递通知",
  "delivery failed": "投递重试记录",
  "nudge failed": "投递重试记录",
  "nudge did not help": "投递重试记录",
  "resume failed": "投递重试记录",
  "completed, review it": "任务完成待审阅",
  "idle, give it the next step or review it": "代理空闲待安排",
  "new mission, plan it and assign tasks": "新项目待规划",
  "report, review it (name its revision)": "报告待审阅",
  "resident approved": "常驻代理已启用",
  "stop failed": "停止代理失败",
  disk: "磁盘告警",
  "disk space on this host": "磁盘告警",
  "disk space back on this host": "磁盘空间已恢复",
  "no room for the gate on this host": "门禁空间不足",
  "host faults at the gate (the host's, not the work's)": "门禁宿主机故障",
  "the base disagreed with itself at the gate (the host's)": "门禁基线异常",
  "main red": "主干红灯",
  "a source's main is red on a check (its gates wait)": "主干红灯",
  "a source's main is green again": "主干已恢复绿灯",
  "source away": "源码目录不可用",
  "a mission's source is not a directory on this host, or not one git can read (its branches wait)":
    "源码目录不可用",
  "a mission's source is back on this host": "源码目录已恢复",
  "new charter not typed": "新章程待同步",
  "background job past its bound": "后台任务超时",
  "a source hold expired": "源码锁定已过期",
  "an objective ran out of attempts and yielded its slot": "目标已让出配额",
  "an objective closed: solved on the base (not a rejection)": "目标已在主干解决",
  "a backlog names an order no task can meet": "待办依赖异常",
  "a task went over its budget twice": "任务连续超预算",
  "the integrator's drain reached its bound (gates stopped)": "集成器排空超时",
  "the model's error ended a worker's engine for good (not revived)": "模型错误致引擎终止",
  "a task's engine or model label is not available on this host (no start is made)": "引擎或模型不可用",
  "a mission source's main advanced outside spawn integrate (refresh your view of main)":
    "主干外部更新通知",
  "main or a sibling moved under a task and conflicts with it (replan: write its next contract revision, or cancel it)":
    "分支冲突待重规划",
  "scheduled follow-up": "定时跟进提醒",
  "operational alert (supervisor first — handle or escalate with 'for the owner:')": "运维告警",
};

const LABEL_SEGMENT_ZH: Record<string, string> = {
  idle: "空闲",
  stuck: "停滞",
  stalled: "停滞",
  working: "工作中",
  waiting: "等待中",
  blocked: "已阻塞",
  completed: "已完成",
  unreachable: "失联",
  ended: "已结束",
  supervisor: "主控",
};

export function localizeEscalationLabel(label: string, locale: Locale = "en"): string {
  if (locale !== "zh" || !label) return label;
  return label
    .split(" · ")
    .map((part) => {
      const trimmed = part.trim();
      const hit = Object.hasOwn(LABEL_SEGMENT_ZH, trimmed.toLowerCase()) ? LABEL_SEGMENT_ZH[trimmed.toLowerCase()] : undefined;
      if (hit) return hit;
      if (/^resident\s+/i.test(trimmed)) return `常驻 ${trimmed.replace(/^resident\s+/i, "")}`;
      if (/^last:\s*/i.test(trimmed)) return `最近：${trimmed.replace(/^last:\s*/i, "")}`;
      return trimmed;
    })
    .join(" · ");
}

export const escalationTitle = (why: string, locale: Locale): string =>
  locale === "zh"
    ? (Object.hasOwn(ESCALATION_WHY_ZH, why.trim().toLowerCase()) ? ESCALATION_WHY_ZH[why.trim().toLowerCase()] : why)
    : why.charAt(0).toUpperCase() + why.slice(1);

export function haltWords(
  reason: string,
  gone: readonly string[] | null,
  locale: Locale = "en",
): { detail: string; full: string | null } {
  const localized = localizeHaltReason(reason, locale);
  if (!gone || gone.length === 0) return { detail: localized, full: null };
  const shown = gone.slice(0, GONE_SHOWN).join(", ");
  const rest = gone.length - GONE_SHOWN;
  const prefix = locale === "zh" ? `${localized}；缺失场景：` : `${localized}; gone: `;
  const suffix = rest > 0 ? (locale === "zh" ? ` 等其余 ${rest} 项` : ` and ${rest} more`) : "";
  return { detail: `${prefix}${shown}${suffix}`, full: rest > 0 ? `${prefix}${gone.join(", ")}` : null };
}

const ALERT_TITLES: Record<string, readonly [en: string, zh: string]> = {
  credential_health: ["Credential health check failed", "凭据健康异常"],
  archive_failed: ["Transcript archive failed", "会话归档失败"],
  judge_down: ["The model judge answers no call", "模型评审无响应"],
  load_high: ["This host is overloaded", "本机负载过高"],
  integrator_down: ["The integrator is down", "集成器离线"],
  controller_behind: ["A landing waits for its deploy", "合入等待部署同步"],
  deploy_failed: ["A deploy failed", "部署失败"],
  mission_halted: ["A mission is halted", "任务已阻断"],
  node_lost: ["A node does not answer", "节点失联无响应"],
  task_undelivered: ["A task was never delivered", "任务未成功下发"],
  admission_wait: ["Work waits for room", "任务排队等待准入空间"],
  backup_stale: ["A backup is late", "备份已延迟"],
  source_away: ["A mission's source is not a directory on this host", "任务源码目录在本机不可用"],
  validator_defect: ["A validator fails on main too", "main 分支验证器同样失败"],
  task_parked: ["A task is parked: load-sensitive twice", "任务因负载敏感两次被搁置"],
  mission_idle: ["A mission has no work", "任务线当前无待办作业"],
  message_not_taken: ["A message was not taken", "消息未被 Agent 接收"],
  owner_request_waiting: ["An owner's landing waits for its verdict", "Owner 合入请求等待裁决"],
  guardrail_out_of_range: ["A guardrail is out of its range", "护栏指标超出阈值"],
  drill_failed: ["A restore drill failed", "恢复演练失败"],
  server_error: ["A server error was recorded", "已记录服务器错误"],
  source_main_red: ["A source main is red on a gate scenario", "源码 main 在门禁场景上为红"],
  host_fault_streak: ["A mission keeps getting host-fault verdicts", "任务线连续收到宿主故障裁决"],
  node_gate_host_fault: ["A gate failed on candidate and base on a node", "节点门禁在候选与基线两侧均失败"],
  remote_agent_dead_letter: ["A remote agent job is dead-lettered", "远端代理作业进入死信"],
  remote_agent_unreported: ["A remote agent's report was refused", "远端代理提交被拒绝"],
  remote_queue_admission_blocked: [
    "A queued remote agent job cannot be admitted",
    "远端代理排队受阻",
  ],
  rewrite_refused: ["A history rewrite was refused", "历史改写被拒绝"],
  feature_map_sync_stuck: ["A mission's feature map sync is stuck", "任务线能力地图自动同步受阻"],
  frontier_planner_stuck: ["A mission's frontier planner is stuck", "任务线前沿规划器受阻"],
  code_bloat: ["Code bloat semantic audit flagged", "代码肥语义巡检发现问题"],
  graft_unhealthy: ["Graft sync is unhealthy", "Graft 同步异常"],
  graft_watchdog_stale: ["Graft watchdog reporting is stale", "Graft 巡检上报中断"],
  graft_host_alert: ["Graft host watchdog raised an alert", "Graft 节点巡检告警"],
  unverified_landings: ["Landed objectives awaiting verification", "已落地目标待验证"],
  postgres_crash: ["Database crash recorded in log", "数据库日志出现崩溃记录"],
  model_auth: ["Model authentication requires renewal", "模型认证需要重新授权"],
  cost_budget: ["Cost budget limit reached", "费用预算达到上限"],
  disk_low: ["Disk space is running low", "磁盘空间不足"],
  memory_low: ["Available memory is running low", "可用内存不足"],
  tmpfs_high: ["Tmpfs usage is high", "内存盘使用率偏高"],
  database_size: ["Database size grew past threshold", "数据库体积超出阈值"],
  gate_degradation: ["Gate execution is degraded", "门禁执行出现降级"],
  gate_toolchain_unhealthy: ["Node gate toolchain is unhealthy", "节点门禁工具链异常"],
  command_failed: ["Session command failed", "会话指令执行失败"],
  agy_version_untested: ["Untested AGY version detected", "检测到未验证的 AGY 版本"],
  core_lines_stale: ["Core telemetry lines are stale", "核心遥测指标已过期"],
};

const UNREAD_TITLE = ["Spawn has read nothing of a transcript since a message was typed", "输入消息后尚未读取到会话日志"] as const;
const CRITIC_NEEDED_TITLE = ["Anti-churn pause · awaiting external critic brief", "连续自治熔断 · 等待外部产品验收简报"] as const;
export const CRITIC_BRIEF_PATH = "docs/feature-map/frontier-brief.md";

export const isCriticNeededAlert = (alert: Pick<Alert, "kind"> & Partial<Pick<Alert, "key">>): boolean =>
  alert.kind === "frontier_planner_stuck" && typeof alert.key === "string" && alert.key.includes(":critic_needed");

export const alertActionHint = (alert: Pick<Alert, "kind"> & Partial<Pick<Alert, "key">>, locale: Locale = "en"): string | null =>
  isCriticNeededAlert(alert)
    ? locale === "zh"
      ? `请刷新 ${CRITIC_BRIEF_PATH} 或合入外部产品验收波次后自动解除`
      : `Refresh ${CRITIC_BRIEF_PATH} or land a product wave to resume`
    : null;

export function alertTitle(
  alert: Pick<Alert, "kind" | "subject"> & Partial<Pick<Alert, "key" | "evidence">>,
  named: string | null = null,
  locale: Locale = "en",
): string {
  const evidence = (alert.evidence ?? null) as { read_since_typed?: unknown } | null;
  const unread = alert.kind === "message_not_taken" && evidence?.read_since_typed === 0;
  const pair = unread ? UNREAD_TITLE : (Object.hasOwn(ALERT_TITLES, alert.kind) ? ALERT_TITLES[alert.kind] : undefined);
  const titlePair = isCriticNeededAlert(alert) ? CRITIC_NEEDED_TITLE : pair;
  return `${titlePair ? titlePair[locale === "zh" ? 1 : 0] : alert.kind.replaceAll("_", " ")} · ${named ?? alert.subject}`;
}

export function conflictText(conflicts: number, earlier = 0, locale: Locale = "en"): string | null {
  const total = conflicts + earlier;
  if (total < 2) return null;
  return locale === "zh"
    ? `因冲突打回 ${total} 次${earlier > 0 ? `（${earlier} 次在早前尝试）` : ""}`
    : `sent back ${total} times as a conflict${earlier > 0 ? `, ${earlier} on earlier attempts` : ""}`;
}

const TASK_LABEL_ZH: Record<string, string> = {
  "waiting for its worker": "等待执行者",
  "in work": "执行中",
  in_progress: "进行中",
  assigned: "已分配",
  delivered: "执行中",
  revise: "待修订",
  stuck: "停滞",
  idle: "空闲",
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

export const taskLabelText = (label: string, locale: Locale = "en"): string =>
  locale === "zh" ? (Object.hasOwn(TASK_LABEL_ZH, label) ? TASK_LABEL_ZH[label] : label) : label;

export function agentName(
  agent: FleetAgent,
  context: FleetContext,
  task: TaskRef | null = heldTask(agent, context),
): string {
  if (agent.role === "supervisor") return "supervisor";
  const resident = residentName(agent, context);
  const taskTag = task ? `${task.mission_name}${task.task_id !== null ? ` T${task.task_id}` : ""}` : null;
  if (resident) return `resident · ${taskTag ?? resident}`;
  if (taskTag) return `worker · ${taskTag}`;
  return agent.agent_id || agent.session_id;
}

export function nameTask(agent: FleetAgent, context: FleetContext): TaskRef | null {
  const held = heldTask(agent, context);
  if (held || agent.role === "supervisor" || residentName(agent, context)) return held;
  return (
    context.lastTasks.get(agent.session_id) ??
    (agent.agent_id ? context.lastTasks.get(agent.agent_id) : undefined) ??
    null
  );
}

export function agentNames(
  agents: readonly FleetAgent[],
  context: FleetContext,
): Map<string, string> {
  const names = new Map<string, string>();
  const bySame = new Map<string, FleetAgent[]>();
  for (const agent of agents) {
    const name = agentName(agent, context, nameTask(agent, context));
    names.set(agent.session_id, name);
    const same = bySame.get(name);
    if (same) same.push(agent);
    else bySame.set(name, [agent]);
  }
  for (const [name, same] of bySame) {
    if (same.length < 2) continue;
    const words = same.map(
      (a) => a.session_id.split(/[_\-.]/).filter(Boolean).pop() ?? a.session_id,
    );
    const tails = same.map((a) => a.session_id.slice(-6));
    const suffixes =
      new Set(words).size === same.length
        ? words
        : new Set(tails).size === same.length
          ? tails
          : same.map((a) => a.session_id);
    same.forEach((a, i) => names.set(a.session_id, `${name} · ${suffixes[i]}`));
  }
  return names;
}

export function agentMatches(
  query: string,
  fields: ReadonlyArray<string | null | undefined>,
): boolean {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (words.length === 0) return true;
  const text = fields.filter(Boolean).join(" \n ").toLowerCase();
  return words.every((w) => text.includes(w));
}

export function shortAgentId(id: string): string {
  const bare = id.replace(/^(?:agent|session)_/, "");
  const words = bare.split(/[_-]/).filter((w) => w !== "" && !/^[0-9a-f]{8,}$/i.test(w));
  return (words.length > 0 ? words : bare.split(/[_-]/).filter(Boolean)).join(" ");
}

export const currentToolText = (activity: Activity): string | null =>
  !activity.current_tool
    ? null
    : activity.current_tool_summary
      ? `${activity.current_tool} · ${activity.current_tool_summary}`
      : activity.current_tool;

export function doingWords(agent: FleetAgent, task: TaskRef | null, locale: Locale = "en"): string {
  const zh = locale === "zh";
  if (agent.status?.kind === "working") {
    const tool = currentToolText(agent.activity);
    if (tool) return zh ? `运行 ${tool}` : `running ${tool}`;
    const job = agent.activity.jobs[0];
    if (job) return zh ? `等待后台 ${job.kind} 任务` : `waiting on its background ${job.kind} job`;
  }
  if (
    task &&
    task.state !== "assigned" &&
    task.state !== "delivered" &&
    agent.status?.kind !== "working"
  ) {
    return taskLabelText(task.label, locale);
  }
  return statusWords(agent.status, locale).label;
}

const REPLY_FOCUS_MS = 10_000;
let pendingReplyFocus: { session: string; at: number } | null = null;

export function requestReplyFocus(session: string, now = Date.now()): void {
  pendingReplyFocus = { session, at: now };
}

export function takeReplyFocus(session: string, now = Date.now()): boolean {
  if (pendingReplyFocus === null || pendingReplyFocus.session !== session) return false;
  const fresh = now - pendingReplyFocus.at <= REPLY_FOCUS_MS;
  pendingReplyFocus = null;
  return fresh;
}
