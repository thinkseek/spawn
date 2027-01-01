import type { Locale } from "../../i18n.ts";
import { tr } from "../ui";
import type { SwarmAgentItem, SwarmPulseBucket, SwarmRoleKind, SwarmStatusFilter } from "./SwarmOverview.tsx";

export type SwarmGroupMode = "auto" | "status" | "node" | "flat";
export type EffectiveSwarmGroupMode = "status" | "node" | "flat";
export type SwarmRoleFilter = "all" | SwarmRoleKind;

export const SWARM_GROUP_AUTO_THRESHOLD = 24;
export const SWARM_GUARDIAN_COMPACT_THRESHOLD = 8;
export const SWARM_NODE_SELECT_THRESHOLD = 6;
export const SWARM_PAGE_SIZE = 40;
export const SWARM_RESIDENT_PREVIEW_CAP = 8;
export const SWARM_COMPACT_ANIMATED_PULSE_CAP = 12;

const BUCKET_ORDER: readonly SwarmPulseBucket[] = ["attention", "working", "queued", "idle", "unknown", "error"];
const QUIET_BUCKETS: ReadonlySet<SwarmPulseBucket> = new Set(["idle", "unknown", "error"]);

export interface SwarmGroup {
  id: string;
  title: string;
  tone: "amber" | "green" | "blue" | "slate" | "red";
  items: SwarmAgentItem[];
  attentionCount: number;
  workingCount: number;
  idleCount: number;
  nodeCount: number;
  defaultCollapsed: boolean;
}

export function effectiveSwarmGroupMode(
  mode: SwarmGroupMode,
  itemCount: number,
  statusFilter: SwarmStatusFilter,
  nodeFilter: string,
): EffectiveSwarmGroupMode {
  if (mode !== "auto") return mode;
  if (itemCount < SWARM_GROUP_AUTO_THRESHOLD) return "flat";
  return statusFilter !== "all" ? (nodeFilter === "all" ? "node" : "flat") : "status";
}

export function bucketPulseTone(b: SwarmPulseBucket): "amber" | "green" | "blue" | "slate" | "red" {
  return b === "attention" ? "amber" : b === "working" ? "green" : b === "queued" ? "blue" : b === "error" ? "red" : "slate";
}

const BUCKET_TITLE: Record<SwarmPulseBucket, [string, string]> = {
  attention: ["需关注 / 待拍板", "Needs Attention"],
  working: ["执行中", "Working"],
  queued: ["排队中", "Queued"],
  idle: ["待命", "Standby"],
  unknown: ["状态未知", "Unknown"],
  error: ["异常 / 离线", "Error / Offline"],
};

export function buildSwarmGroups(
  items: readonly SwarmAgentItem[],
  groupMode: Exclude<EffectiveSwarmGroupMode, "flat">,
  locale: Locale,
): SwarmGroup[] {
  if (items.length === 0) return [];
  if (groupMode === "status") {
    const byBucket = new Map<SwarmPulseBucket, SwarmAgentItem[]>();
    for (const it of items) (byBucket.get(it.bucket) ?? byBucket.set(it.bucket, []).get(it.bucket)!).push(it);
    const hasActive = (byBucket.get("attention")?.length ?? 0) + (byBucket.get("working")?.length ?? 0) + (byBucket.get("queued")?.length ?? 0) > 0;
    const large = items.length >= SWARM_GROUP_AUTO_THRESHOLD;
    return BUCKET_ORDER.flatMap((b) => {
      const list = byBucket.get(b);
      if (!list?.length) return [];
      const [zh, en] = BUCKET_TITLE[b];
      return [{
        id: `status:${b}`, title: tr(locale, zh, en), tone: bucketPulseTone(b), items: list,
        attentionCount: b === "attention" ? list.length : 0, workingCount: b === "working" ? list.length : 0,
        idleCount: b === "idle" ? list.length : 0, nodeCount: new Set(list.map((x) => x.node)).size,
        defaultCollapsed: large && hasActive && QUIET_BUCKETS.has(b),
      }];
    });
  }
  const byNode = new Map<string, SwarmAgentItem[]>();
  for (const it of items) (byNode.get(it.node) ?? byNode.set(it.node, []).get(it.node)!).push(it);
  const groups = Array.from(byNode.entries()).map(([node, list]) => {
    const attentionCount = list.filter((x) => x.bucket === "attention").length;
    const workingCount = list.filter((x) => x.bucket === "working").length;
    const idleCount = list.filter((x) => x.bucket === "idle").length;
    const hasErr = list.some((x) => x.bucket === "error");
    const tone: SwarmGroup["tone"] = attentionCount > 0 ? "amber" : workingCount > 0 ? "green" : hasErr ? "red" : "slate";
    return { id: `node:${node}`, title: node, tone, items: list, attentionCount, workingCount, idleCount, nodeCount: 1, defaultCollapsed: false };
  }).sort((a, b) => b.attentionCount - a.attentionCount || b.workingCount - a.workingCount || b.items.length - a.items.length || a.title.localeCompare(b.title));
  if (groups.length > 6 && groups.some((g) => g.attentionCount > 0 || g.workingCount > 0)) {
    for (const g of groups) if (g.attentionCount === 0 && g.workingCount === 0) g.defaultCollapsed = true;
  }
  return groups;
}

export function deriveDistributionSegments(counts: Record<SwarmStatusFilter, number>) {
  if (counts.all <= 0) return [];
  return BUCKET_ORDER.flatMap((bucket) =>
    counts[bucket] > 0 ? [{ bucket, count: counts[bucket], pct: (counts[bucket] / counts.all) * 100 }] : [],
  );
}

export function paginateWindow<T>(items: readonly T[], limit: number) {
  const cap = Math.max(1, limit);
  return items.length <= cap
    ? { visible: items, remaining: 0, total: items.length }
    : { visible: items.slice(0, cap), remaining: items.length - cap, total: items.length };
}
