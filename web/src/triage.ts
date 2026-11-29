// Thin Pull-vs-Push projection layer for Home and TriageInboxDrawer.
// All classification, noise absorption, deduplication, burst coalescing, and cadence
// decisions are computed on the backend (`crates/spawn-cli/src/serve/triage.rs`).
// Runtime imports are type-only so `node --test` runs directly and Feature Map edges stay pure.

import type { AgentCadence } from "./fleet.ts";
import type { Digest, MissionProgressSummary, SystemStatusModel } from "./home.ts";
import type { Locale } from "./i18n.ts";

export type BoundaryKind = "risk" | "stall" | "verify" | "tradeoff" | "org";
export type TriageTier = "interrupt" | "inbox";

export interface ServerTriageEntry {
  id: string;
  source: "approval" | "need" | "control";
  boundary: BoundaryKind;
  tier: TriageTier;
  title: string;
  detail: string | null;
  full: string | null;
  since_ms: number | null;
  session: string | null;
  command: string | null;
  resume: { mission: number; halt: number } | null;
  coalesced_count: number;
  extra_details: string[];
  can_snooze: boolean;
}

export interface ServerTriage {
  items: ServerTriageEntry[];
  total_count: number;
  interrupt_count: number;
  absorbed_count: number;
  coalesced_count: number;
  by_boundary: Record<BoundaryKind, number>;
}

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

export const BOUNDARY_KINDS: readonly BoundaryKind[] = [
  "risk",
  "stall",
  "verify",
  "tradeoff",
  "org",
];

export type PushTier = "absorb" | TriageTier;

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

export interface TriageEntry {
  id: string;
  source: "approval" | "need" | "control";
  boundary: BoundaryKind;
  tier: TriageTier;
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

/**
 * Project backend-triaged entries with client-side 30m snooze preferences and
 * local control-plane freshness warning.
 */
export function projectTriageView(input: {
  serverTriage: ServerTriage | null | undefined;
  freshnessLevel: "fresh" | "aging" | "frozen";
  snoozedUntilByKey?: Readonly<Record<string, number>>;
  nowMs: number;
  locale: Locale;
}): TriageModel {
  const { serverTriage, freshnessLevel, snoozedUntilByKey = {}, nowMs, locale } = input;
  const byBoundary: Record<BoundaryKind, number> = {
    risk: 0,
    stall: 0,
    verify: 0,
    tradeoff: 0,
    org: 0,
  };
  const items: TriageEntry[] = [];
  const interruptItems: TriageEntry[] = [];
  const inboxItems: TriageEntry[] = [];
  let snoozedCount = 0;

  if (freshnessLevel === "frozen") {
    const frozenEntry: TriageEntry = {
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
    };
    items.push(frozenEntry);
    interruptItems.push(frozenEntry);
    byBoundary.stall += 1;
  }

  for (const raw of serverTriage?.items ?? []) {
    const canSnooze = raw.can_snooze && raw.boundary !== "risk";
    if (canSnooze && (snoozedUntilByKey[raw.id] ?? 0) > nowMs) {
      snoozedCount += 1;
      continue;
    }
    const entry: TriageEntry = {
      id: raw.id,
      source: raw.source,
      boundary: raw.boundary,
      tier: raw.tier,
      title: raw.title,
      detail: raw.detail,
      full: raw.full,
      since_ms: raw.since_ms,
      session: raw.session,
      command: raw.command,
      resume: raw.resume,
      coalescedCount: raw.coalesced_count,
      extraDetails: raw.extra_details,
      canSnooze,
    };
    items.push(entry);
    byBoundary[entry.boundary] += 1;
    if (entry.tier === "interrupt") interruptItems.push(entry);
    else inboxItems.push(entry);
  }

  return {
    items,
    interruptItems,
    inboxItems,
    totalCount: items.length,
    interruptCount: interruptItems.length,
    absorbedCount: serverTriage?.absorbed_count ?? 0,
    coalescedCount: serverTriage?.coalesced_count ?? 0,
    snoozedCount,
    byBoundary,
  };
}

/** Format server-evaluated agent cadence state (`flowing` / `quiet_long` / `idle`). */
export function formatCadenceLabel(
  cadence: AgentCadence | null | undefined,
  silenceMs: number | null | undefined,
  locale: Locale,
): string | null {
  if (cadence === "flowing") {
    return locale === "zh" ? "节拍正常" : "on cadence";
  }
  if (cadence === "quiet_long") {
    if (silenceMs !== null && silenceMs !== undefined) {
      const min = Math.max(1, Math.round(silenceMs / 60_000));
      const dur =
        min < 60
          ? locale === "zh"
            ? `${min}分钟`
            : `${min}m`
          : locale === "zh"
            ? `${Math.round(min / 60)}小时`
            : `${Math.round(min / 60)}h`;
      return locale === "zh" ? `静默 ${dur}` : `quiet ${dur}`;
    }
    return locale === "zh" ? "静默较久" : "quiet long";
  }
  return null;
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
