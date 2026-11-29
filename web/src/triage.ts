// Pure Pull-vs-Push Triage, Cadence & Brief engine for Home and TriageInboxDrawer.
// Runtime imports are type-only (plus zero-dep literals) so `node --test` executes
// directly and Feature Map dependency boundaries remain strictly decoupled.

import type { FleetAgent } from "./fleet.ts";
import type {
  Digest,
  MissionProgressSummary,
  NeedItem,
  SystemStatusModel,
} from "./home.ts";
import type { Locale } from "./i18n.ts";

export type TrustMode = "verbose" | "balanced" | "quiet";

export const TRUST_MODE_KEY = "spawn.home.trust_mode";
export const TRIAGE_SNOOZE_KEY = "spawn.triage.snoozed";
export const DEFAULT_SNOOZE_MS = 30 * 60_000;

export const TRUST_MODES: readonly TrustMode[] = ["verbose", "balanced", "quiet"];

export function trustModeMeta(
  mode: TrustMode,
  locale: Locale,
): { label: string; hint: string } {
  switch (mode) {
    case "verbose":
      return locale === "zh"
        ? { label: "磨合观察", hint: "展开进程活性、更多在途任务与主机指标" }
        : { label: "Verbose", hint: "Expanded task cadence, tool activity & host telemetry" };
    case "balanced":
      return locale === "zh"
        ? { label: "常态托管", hint: "稳定布局展示总览，推送已过滤收进通知箱" }
        : { label: "Balanced", hint: "Stable layout for pull checks; filtered push in Inbox" };
    case "quiet":
      return locale === "zh"
        ? { label: "静默值守", hint: "极简首屏，仅保留顶部硬阻断与核心完成度" }
        : { label: "Quiet", hint: "Minimal canvas; interrupt only on hard blockers" };
  }
}

export type BoundaryKind = "risk" | "tradeoff" | "stall" | "verify" | "org";

export const BOUNDARY_KINDS: readonly BoundaryKind[] = [
  "risk",
  "stall",
  "verify",
  "tradeoff",
  "org",
];

export type PushTier = "absorb" | "inbox" | "interrupt";

export type BoundaryTone = "danger" | "warning" | "purple" | "info";

export function boundaryMeta(
  kind: BoundaryKind,
  locale: Locale,
): { label: string; hint: string; tone: BoundaryTone } {
  switch (kind) {
    case "risk":
      return locale === "zh"
        ? { label: "不可逆风险", hint: "破坏性变更、外部副作用或敏感凭证", tone: "danger" }
        : { label: "Irreversible Risk", hint: "Destructive change, external side effect or secret", tone: "danger" };
    case "stall":
      return locale === "zh"
        ? { label: "停滞死角", hint: "执行停滞、死循环或外部环境阻塞", tone: "warning" }
        : { label: "Stall & Blocker", hint: "Looping, stalled execution or env outage", tone: "warning" };
    case "verify":
      return locale === "zh"
        ? { label: "验收核查", hint: "反作弊预警、人工审美与架构验收边界", tone: "purple" }
        : { label: "Verify & Audit", hint: "Anti-gaming alert, subjective UX or architecture gate", tone: "purple" };
    case "tradeoff":
      return locale === "zh"
        ? { label: "价值权衡", hint: "多目标取舍、意图模糊或交互确认", tone: "warning" }
        : { label: "Decision & Trade-off", hint: "Value conflict, ambiguity or interactive choice", tone: "warning" };
    case "org":
      return locale === "zh"
        ? { label: "协作签收", hint: "跨团队等待、外部审批或里程碑签收", tone: "info" }
        : { label: "Coord & Sign-off", hint: "Cross-team wait, external approval or milestone sign-off", tone: "info" };
  }
}

export interface TriageApprovalLike {
  id: string;
  kind: string;
  session_id: string | null;
  agent_id: string | null;
  label: string;
  summary: string | null;
  excerpt: string;
  options: ReadonlyArray<{
    id: string;
    label: string;
    danger: boolean;
    action: string;
  }>;
  resume: { mission: number; halt: number } | null;
  judgement: { state: string | null; needs_human: number | null; reason: string | null } | null;
  detected_at_ms: number | null;
}

const RISK_RE =
  /\b(drop|delete|truncate|destroy|reset\s+--hard|force[- ]push|deploy|publish|prod[- ]?release|release[- ]to[- ]prod|publish[- ]to[- ]prod|production|prod|payment|billing|transfer|secret|credential|password|keychain|rm\s+-rf?)\b|删库|销毁|覆盖|重置|生产|发布|上线|扣款|资金|凭证|密钥|越权|高危/i;
const STALL_RE =
  /\b(halted?|stuck|stalled?|deadlock|loop|offline|outage|integrator_down|judge_down|node_lost|behind|unreachable|timeout|expired?)\b|停滞|死循环|卡死|断连|离线|暂停|阻断|失败|超时|过期|阻塞/i;
const VERIFY_RE =
  /\b(validator_defect|too[- ]?fast|assert(?:ion|s)?|skip(?:ped|ping)?|ignor(?:e|ed)|tamper(?:ed|ing)?|cheat(?:ing|ed)?|visual|layout|architect(?:ure)?|debt|gate)\b|断言|篡改|作弊|偏快|视觉|审美|架构|门禁|验收/i;
const ANTI_GAMING_RE =
  /\b(validator_defect|too[- ]?fast|tamper(?:ed|ing)?|cheat(?:ing|ed)?|assert(?:ion|s)?|skip(?:ped|ping)?)\b|断言|篡改|作弊|偏快/i;
const ORG_RE =
  /\b(org|legal|compliance|team|sign[- ]?off|external|owner_request_waiting|hold|source_away|third[- ]?party)\b|法务|合规|跨团队|外部|协商|签收|背书|到期|源.*等待/i;
const TRADEOFF_RE =
  /\b(conflict|ambigui(?:ty|ous)|tradeoff|trade-off|scope|choice|clarify|decide|question)\b|冲突|权衡|取舍|模糊|范围|选择|决定|确认/i;

export interface BoundaryClassification {
  boundary: BoundaryKind;
  tier: Exclude<PushTier, "absorb">;
}

/** Classify an interactive Approval / live pane prompt into a 5-way objective boundary & severity tier. */
export function classifyApprovalBoundary(
  item: TriageApprovalLike,
): BoundaryClassification {
  const combined = `${item.kind} ${item.label} ${item.summary ?? ""} ${item.excerpt}`;
  if (item.options.some((opt) => opt.danger) || RISK_RE.test(combined)) {
    return { boundary: "risk", tier: "interrupt" };
  }
  if (item.kind === "mission_halted") {
    return { boundary: "stall", tier: "interrupt" };
  }
  if (ANTI_GAMING_RE.test(combined)) {
    return { boundary: "verify", tier: "interrupt" };
  }
  if (ORG_RE.test(combined)) {
    return { boundary: "org", tier: "inbox" };
  }
  if (STALL_RE.test(combined)) {
    return { boundary: "stall", tier: "inbox" };
  }
  if (item.kind === "choice" || TRADEOFF_RE.test(combined)) {
    return { boundary: "tradeoff", tier: "inbox" };
  }
  if (VERIFY_RE.test(combined)) {
    return { boundary: "verify", tier: "inbox" };
  }
  return { boundary: "tradeoff", tier: "inbox" };
}

function needAlertKind(item: Pick<NeedItem, "key" | "alertKind">): string | null {
  if (item.alertKind) return item.alertKind;
  if (!item.key.startsWith("alert:")) return null;
  const raw = item.key.slice("alert:".length);
  const sep = raw.indexOf(":");
  return (sep === -1 ? raw : raw.slice(0, sep)) || null;
}

/** Classify a NeedItem from `/api/attention`, `/api/alerts`, or halted missions into 5 objective boundaries. */
export function classifyNeedBoundary(item: NeedItem): BoundaryClassification {
  const alertKind = needAlertKind(item);
  const combined = `${item.key} ${alertKind ?? ""} ${item.title} ${item.detail ?? ""} ${item.full ?? ""}`;

  if (item.key === "control:frozen") {
    return { boundary: "stall", tier: "interrupt" };
  }
  if (RISK_RE.test(combined)) {
    return { boundary: "risk", tier: "interrupt" };
  }
  if (item.key.startsWith("halted:") || alertKind === "mission_halted") {
    return { boundary: "stall", tier: "interrupt" };
  }
  if (
    alertKind === "deploy_failed" ||
    alertKind === "integrator_down" ||
    alertKind === "judge_down" ||
    alertKind === "node_lost"
  ) {
    return { boundary: "stall", tier: "interrupt" };
  }
  if (item.key.startsWith("disk:") || item.key === "memory") {
    return { boundary: "stall", tier: item.tone === "act" ? "interrupt" : "inbox" };
  }
  if (alertKind === "validator_defect" || VERIFY_RE.test(combined)) {
    return {
      boundary: "verify",
      tier: ANTI_GAMING_RE.test(combined) ? "interrupt" : "inbox",
    };
  }
  if (
    item.key.startsWith("hold:") ||
    alertKind === "owner_request_waiting" ||
    alertKind === "source_away" ||
    ORG_RE.test(combined)
  ) {
    return { boundary: "org", tier: "inbox" };
  }
  if (
    alertKind === "agent_stuck" ||
    alertKind === "task_stalled" ||
    alertKind === "task_undelivered" ||
    alertKind === "controller_behind" ||
    STALL_RE.test(combined)
  ) {
    const severe =
      item.tone === "act" &&
      /\b(halted?|stuck|stalled?|down|lost|deadlock|loop)\b|停滞|死循环|卡死|失联|阻断/i.test(
        combined,
      );
    return { boundary: "stall", tier: severe ? "interrupt" : "inbox" };
  }
  if (TRADEOFF_RE.test(combined)) {
    return { boundary: "tradeoff", tier: "inbox" };
  }
  return { boundary: "tradeoff", tier: "inbox" };
}

export interface TriageEntry {
  id: string;
  source: "approval" | "need" | "control";
  boundary: BoundaryKind;
  tier: Exclude<PushTier, "absorb">;
  title: string;
  detail: string | null;
  full: string | null;
  since_ms: number | null;
  session: string | null;
  command: string | null;
  resume: { mission: number; halt: number } | null;
  coalescedCount: number;
  extraDetails: string[];
  canSnooze: boolean;
}

export interface TriageModel {
  items: TriageEntry[];
  interruptItems: TriageEntry[];
  inboxItems: TriageEntry[];
  totalCount: number;
  interruptCount: number;
  absorbedCount: number;
  coalescedCount: number;
  snoozedCount: number;
  byBoundary: Record<BoundaryKind, number>;
}

export interface TriageInput {
  needs: readonly NeedItem[];
  allNeeds?: readonly NeedItem[];
  approvals: readonly TriageApprovalLike[];
  freshnessLevel: "fresh" | "aging" | "frozen";
  snoozedUntilByKey?: Readonly<Record<string, number>>;
  nowMs: number;
  locale: Locale;
}

const BOUNDARY_PRIORITY: Record<BoundaryKind, number> = {
  risk: 0,
  stall: 1,
  verify: 2,
  tradeoff: 3,
  org: 4,
};

function mergeNeedGroupKey(item: NeedItem, boundary: BoundaryKind): string {
  if (item.resume) return `${boundary}:mission:${item.resume.mission}`;
  if (item.session) return `${boundary}:session:${item.session}`;
  const alertKind = needAlertKind(item);
  if (alertKind) return `${boundary}:alert:${alertKind}:${item.key}`;
  return `${boundary}:key:${item.key}`;
}

function emptyBoundaryCounts(): Record<BoundaryKind, number> {
  return { risk: 0, stall: 0, verify: 0, tradeoff: 0, org: 0 };
}

/**
 * Deduplicate, classify, absorb low-noise signals, coalesce bursts, and apply
 * user snoozes to produce a calm Push Triage Inbox model.
 */
export function buildTriageModel(input: TriageInput): TriageModel {
  const {
    needs,
    allNeeds,
    approvals,
    freshnessLevel,
    snoozedUntilByKey = {},
    nowMs,
    locale,
  } = input;

  let absorbedCount = 0;
  let coalescedCount = 0;
  let snoozedCount = 0;

  // Count non-actionable `allNeeds` signals absorbed out of the actionable queue.
  const activeNeedKeys = new Set(needs.map((n) => n.key));
  for (const extra of allNeeds ?? []) {
    if (!activeNeedKeys.has(extra.key)) absorbedCount += 1;
  }

  const entries: TriageEntry[] = [];
  const approvalMissions = new Set<number>();
  const approvalSessions = new Set<string>();

  for (const app of approvals) {
    if (app.resume) approvalMissions.add(app.resume.mission);
    if (app.session_id) approvalSessions.add(app.session_id);
    const { boundary, tier } = classifyApprovalBoundary(app);
    const id = `approval:${app.id}`;
    const canSnooze = boundary !== "risk";
    if (canSnooze && (snoozedUntilByKey[id] ?? 0) > nowMs) {
      snoozedCount += 1;
      continue;
    }
    entries.push({
      id,
      source: "approval",
      boundary,
      tier,
      title: app.agent_id ? `${app.agent_id} · ${app.label}` : app.label,
      detail: app.summary ?? (app.excerpt || null),
      full: app.excerpt || null,
      since_ms: app.detected_at_ms,
      session: app.session_id,
      command: null,
      resume: app.resume,
      coalescedCount: 1,
      extraDetails: [],
      canSnooze,
    });
  }

  // Filter out needs already represented by a live interactive approval, then coalesce bursts.
  const needGroups = new Map<string, TriageEntry>();
  for (const item of needs) {
    if (item.resume && approvalMissions.has(item.resume.mission)) {
      absorbedCount += 1;
      continue;
    }
    if (
      item.session &&
      approvalSessions.has(item.session) &&
      (item.key.startsWith("question:") || item.key.startsWith("attention:"))
    ) {
      absorbedCount += 1;
      continue;
    }
    const { boundary, tier } = classifyNeedBoundary(item);
    const groupKey = mergeNeedGroupKey(item, boundary);
    const existing = needGroups.get(groupKey);
    if (existing) {
      existing.coalescedCount += 1;
      coalescedCount += 1;
      if (tier === "interrupt") existing.tier = "interrupt";
      if (item.since_ms !== null && (existing.since_ms === null || item.since_ms < existing.since_ms)) {
        existing.since_ms = item.since_ms;
      }
      if (!existing.command && item.command) existing.command = item.command;
      const snippet = item.detail ? `${item.title}: ${item.detail}` : item.title;
      if (!existing.extraDetails.includes(snippet)) existing.extraDetails.push(snippet);
      continue;
    }
    const id = `need:${groupKey}`;
    needGroups.set(groupKey, {
      id,
      source: "need",
      boundary,
      tier,
      title: item.title,
      detail: item.detail,
      full: item.full ?? null,
      since_ms: item.since_ms,
      session: item.session,
      command: item.command,
      resume: item.resume ?? null,
      coalescedCount: 1,
      extraDetails: [],
      canSnooze: boundary !== "risk",
    });
  }

  for (const grouped of needGroups.values()) {
    if (grouped.canSnooze && (snoozedUntilByKey[grouped.id] ?? 0) > nowMs) {
      snoozedCount += 1;
      continue;
    }
    entries.push(grouped);
  }

  if (freshnessLevel === "frozen") {
    entries.push({
      id: "control:frozen",
      source: "control",
      boundary: "stall",
      tier: "interrupt",
      title:
        locale === "zh"
          ? "控制面快照更新停滞，请核实节点健康后再派单"
          : "Control-plane snapshot has stalled — verify node health before dispatching",
      detail: null,
      full: null,
      since_ms: null,
      session: null,
      command: null,
      resume: null,
      coalescedCount: 1,
      extraDetails: [],
      canSnooze: false,
    });
  }

  entries.sort((left, right) => {
    const tierDiff = (left.tier === "interrupt" ? 0 : 1) - (right.tier === "interrupt" ? 0 : 1);
    if (tierDiff !== 0) return tierDiff;
    const boundaryDiff = BOUNDARY_PRIORITY[left.boundary] - BOUNDARY_PRIORITY[right.boundary];
    if (boundaryDiff !== 0) return boundaryDiff;
    return (left.since_ms ?? Number.MAX_SAFE_INTEGER) - (right.since_ms ?? Number.MAX_SAFE_INTEGER);
  });

  const byBoundary = emptyBoundaryCounts();
  const interruptItems: TriageEntry[] = [];
  const inboxItems: TriageEntry[] = [];
  for (const entry of entries) {
    byBoundary[entry.boundary] += 1;
    if (entry.tier === "interrupt") interruptItems.push(entry);
    else inboxItems.push(entry);
  }

  return {
    items: entries,
    interruptItems,
    inboxItems,
    totalCount: entries.length,
    interruptCount: interruptItems.length,
    absorbedCount,
    coalescedCount,
    snoozedCount,
    byBoundary,
  };
}

export interface AgentCadenceInfo {
  status: "flowing" | "quiet_long" | "idle";
  silentMs: number | null;
  label: string | null;
}

const QUIET_LONG_MS = 10 * 60_000;

function formatMinutesShort(ms: number, locale: Locale): string {
  const min = Math.max(1, Math.round(ms / 60_000));
  if (min < 60) return locale === "zh" ? `${min}分钟` : `${min}m`;
  const h = Math.round(min / 60);
  return locale === "zh" ? `${h}小时` : `${h}h`;
}

/** Distinguish true active execution from long-silent potential stalls for Humans' Pull view. */
export function evaluateAgentCadence(
  agent: Pick<
    FleetAgent,
    "live" | "state" | "state_since_ms" | "activity" | "last_event_at_ms" | "silence_ms" | "liveness_state"
  >,
  nowMs: number,
  locale: Locale,
): AgentCadenceInfo {
  if (!agent.live) {
    return { status: "idle", silentMs: null, label: null };
  }
  const working =
    agent.state === "WORKING" ||
    agent.activity.current_tool !== null ||
    agent.activity.jobs.length > 0;
  if (!working) {
    return { status: "idle", silentMs: null, label: null };
  }
  const lastAt =
    agent.activity.last_event_at_ms ?? agent.last_event_at_ms ?? agent.state_since_ms;
  const silentMs =
    agent.silence_ms ?? (lastAt !== null ? Math.max(0, nowMs - lastAt) : null);

  if (
    agent.liveness_state === "loop_stalled" ||
    (silentMs !== null && silentMs >= QUIET_LONG_MS)
  ) {
    const dur = silentMs !== null ? formatMinutesShort(silentMs, locale) : "";
    return {
      status: "quiet_long",
      silentMs,
      label:
        locale === "zh"
          ? `静默 ${dur || "较久"}`
          : `quiet ${dur || "long"}`,
    };
  }

  return {
    status: "flowing",
    silentMs,
    label: locale === "zh" ? "节拍正常" : "on cadence",
  };
}

/** Generate a factual 3-line stakeholder update summary ready for copying. */
export function buildStatusBrief(input: {
  status: SystemStatusModel;
  progress: MissionProgressSummary;
  triage: TriageModel;
  digest: Digest | null;
  locale: Locale;
}): string {
  const { status, progress, triage, digest, locale } = input;
  const pct = progress.overallPct !== null ? `${progress.overallPct}%` : "—";
  if (locale === "zh") {
    const line1 = `【系统状态】整体${status.tone === "healthy" ? "健康" : status.tone === "attention" ? "需关注" : "受阻"}：任务完成度 ${pct}（${progress.completedTasks}/${progress.totalTasks}），今日交付 ${progress.landedToday} 项。`;
    const line2 = `【并行进度】${progress.openMissions} 条活跃任务线，${status.workingCount} 个 Agent 正在推进，${status.agentsLive}/${status.agentsTotal} 在线。`;
    const line3 =
      triage.totalCount > 0
        ? `【人工拦截】共 ${triage.totalCount} 项待确认（含 ${triage.interruptCount} 项硬阻断）；${digest ? `当前窗口新增交付 ${digest.landed} / 打回 ${digest.sentBack}。` : ""}`
        : `【人工拦截】当前无待拍板或阻断项，系统按节拍自动推进。`;
    return `${line1}\n${line2}\n${line3}`;
  }
  const line1 = `[Status] ${status.tone.toUpperCase()}: Task completion ${pct} (${progress.completedTasks}/${progress.totalTasks}), ${progress.landedToday} landed today.`;
  const line2 = `[Concurrency] ${progress.openMissions} open missions, ${status.workingCount} agents actively working (${status.agentsLive}/${status.agentsTotal} live).`;
  const line3 =
    triage.totalCount > 0
      ? `[Human Gates] ${triage.totalCount} item(s) waiting (${triage.interruptCount} hard blockers).${digest ? ` Window: ${digest.landed} landed / ${digest.sentBack} sent back.` : ""}`
      : `[Human Gates] 0 blockers waiting; autonomous pipelines are advancing on cadence.`;
  return `${line1}\n${line2}\n${line3}`;
}
