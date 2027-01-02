import type { Locale } from "../../i18n.ts";
import { tr } from "../ui";
import type { SwarmAgentItem, SwarmPulseBucket, SwarmRoleKind, SwarmStatusFilter } from "./SwarmOverview.tsx";

export type SwarmGroupMode = "auto" | "status" | "node" | "flat";
export type EffectiveSwarmGroupMode = "status" | "node" | "flat";
export type SwarmRoleFilter = "all" | SwarmRoleKind;
export type AdaptiveCellTier = "rich" | "medium" | "small" | "micro";
export type CellStatusTone = "attention" | "error" | "working" | "queued" | "idle" | "unknown";

export const SWARM_GROUP_AUTO_THRESHOLD = 24;
export const SWARM_MATRIX_THRESHOLD = 24;
export const SWARM_GUARDIAN_COMPACT_THRESHOLD = 8;
export const SWARM_NODE_SELECT_THRESHOLD = 6;
export const SWARM_RESIDENT_PREVIEW_CAP = 8;
export const SWARM_COMPACT_ANIMATED_PULSE_CAP = 12;

export function adaptiveCellTier(count: number): AdaptiveCellTier {
  if (count <= 8) return "rich";
  if (count <= 24) return "medium";
  if (count <= 64) return "small";
  return "micro";
}

export const CELL_TONE_CLASS: Record<CellStatusTone, string> = {
  attention: "bg-wait-mark ring-1 ring-warning/60",
  error: "bg-fail-mark ring-1 ring-destructive/60",
  working: "bg-ok-mark",
  queued: "bg-info",
  idle: "bg-idle-mark/55 ring-1 ring-inset ring-surface-border",
  unknown: "bg-surface-border/90 ring-1 ring-inset ring-faint-foreground/45",
};

export function slotSaturationTone(used: number, total: number): "ok" | "warn" | "bad" {
  if (total <= 0) return "ok";
  const ratio = used / total;
  if (ratio >= 0.95) return "bad";
  if (ratio >= 0.8) return "warn";
  return "ok";
}

export function buildSlotBlocks(used: number, total: number, maxBlocks = 20): { totalBlocks: number; filledBlocks: number } {
  if (total <= 0) return { totalBlocks: 0, filledBlocks: 0 };
  const totalBlocks = Math.min(total, maxBlocks);
  const filledBlocks = used <= 0 ? 0 : Math.min(totalBlocks, Math.max(1, Math.round((used / total) * totalBlocks)));
  return { totalBlocks, filledBlocks };
}

const BUCKET_ORDER: readonly SwarmPulseBucket[] = ["attention", "working", "queued", "idle", "unknown", "error"];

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
  _statusFilter: SwarmStatusFilter,
  nodeFilter: string,
): EffectiveSwarmGroupMode {
  if (mode !== "auto") return mode;
  if (itemCount < SWARM_GROUP_AUTO_THRESHOLD) return "flat";
  return nodeFilter === "all" ? "node" : "flat";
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
    return BUCKET_ORDER.flatMap((b) => {
      const list = byBucket.get(b);
      if (!list?.length) return [];
      const [zh, en] = BUCKET_TITLE[b];
      return [{
        id: `status:${b}`, title: tr(locale, zh, en), tone: bucketPulseTone(b), items: list,
        attentionCount: b === "attention" ? list.length : 0, workingCount: b === "working" ? list.length : 0,
        idleCount: b === "idle" ? list.length : 0, nodeCount: new Set(list.map((x) => x.node)).size,
        defaultCollapsed: false,
      }];
    });
  }
  const byNode = new Map<string, SwarmAgentItem[]>();
  for (const it of items) (byNode.get(it.node) ?? byNode.set(it.node, []).get(it.node)!).push(it);
  return Array.from(byNode.entries()).map(([node, list]) => {
    const attentionCount = list.filter((x) => x.bucket === "attention").length;
    const workingCount = list.filter((x) => x.bucket === "working").length;
    const idleCount = list.filter((x) => x.bucket === "idle").length;
    const hasErr = list.some((x) => x.bucket === "error");
    const tone: SwarmGroup["tone"] = attentionCount > 0 ? "amber" : workingCount > 0 ? "green" : hasErr ? "red" : "slate";
    return { id: `node:${node}`, title: node, tone, items: list, attentionCount, workingCount, idleCount, nodeCount: 1, defaultCollapsed: false };
  }).sort((a, b) => b.attentionCount - a.attentionCount || b.workingCount - a.workingCount || b.items.length - a.items.length || a.title.localeCompare(b.title));
}

export function deriveDistributionSegments(counts: Record<SwarmStatusFilter, number>) {
  if (counts.all <= 0) return [];
  return BUCKET_ORDER.flatMap((bucket) =>
    counts[bucket] > 0 ? [{ bucket, count: counts[bucket], pct: (counts[bucket] / counts.all) * 100 }] : [],
  );
}
