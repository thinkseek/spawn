// Relation-edge routing, visible-label selection, graph identity, and
// auto-fit decisions.

import { type FeatureMission } from "../features.ts";
import { focusedRelationEdges } from "./canvas.ts";
import { defaultExpandedIds } from "./tree.ts";
import {
  type FeatureMindMapTree,
  type MindMapLayout,
  type MindMapRelationEdge,
  type PositionedMindMapNode,
} from "./types.ts";

type SameColumnLaneTracker = {
  allocate(gutterKey: string, y1: number, y2: number, maxLanes?: number): number;
};

/** Allocates non-overlapping Y-interval lanes for same-column arcs sharing a gutter. */
export function createSameColumnLaneTracker(): SameColumnLaneTracker {
  const lanesByGutter = new Map<string, Array<Array<[number, number]>>>();
  return {
    allocate(gutterKey, y1, y2, maxLanes = 8) {
      const lo = Math.min(y1, y2) - 4;
      const hi = Math.max(y1, y2) + 4;
      let lanes = lanesByGutter.get(gutterKey);
      if (!lanes) {
        lanes = [];
        lanesByGutter.set(gutterKey, lanes);
      }
      for (let i = 0; i < lanes.length; i += 1) {
        if (!lanes[i].some(([a, b]) => lo < b && hi > a)) {
          lanes[i].push([lo, hi]);
          return i;
        }
      }
      if (lanes.length < maxLanes) {
        lanes.push([[lo, hi]]);
        return lanes.length - 1;
      }
      let bestIdx = 0;
      let bestOverlap = Number.POSITIVE_INFINITY;
      for (let i = 0; i < lanes.length; i += 1) {
        let overlaps = 0;
        for (const [a, b] of lanes[i]) {
          if (lo < b && hi > a) overlaps += 1;
        }
        if (overlaps < bestOverlap) {
          bestOverlap = overlaps;
          bestIdx = i;
        }
      }
      lanes[bestIdx].push([lo, hi]);
      return bestIdx;
    },
  };
}

export function buildRelationCurve(
  src: PositionedMindMapNode,
  dst: PositionedMindMapNode,
  parallelIdx: number,
  allNodes: readonly PositionedMindMapNode[],
  laneTracker?: SameColumnLaneTracker,
): { path: string; labelX: number; labelY: number; maxX: number } {
  const srcMidY = src.y + src.height / 2;
  const dstMidY = dst.y + dst.height / 2;
  const sameColumn = Math.abs(src.x - dst.x) < 20;

  if (sameColumn) {
    const x1 = src.x + src.width;
    const y1 = srcMidY;
    const x2 = dst.x + dst.width;
    const y2 = dstMidY;
    const baseRight = Math.max(x1, x2);
    const dy = Math.abs(y2 - y1);

    let nextRightCardLeft = Number.POSITIVE_INFINITY;
    for (const other of allNodes) {
      if (other.id === src.id || other.id === dst.id) continue;
      if (other.x >= baseRight + 4 && other.x < nextRightCardLeft) {
        nextRightCardLeft = other.x;
      }
    }

    const gutterKey = Number.isFinite(nextRightCardLeft)
      ? `${Math.round(baseRight)}:${Math.round(nextRightCardLeft)}`
      : `${Math.round(baseRight)}:open`;
    const laneIdx = laneTracker ? laneTracker.allocate(gutterKey, y1, y2, 8) : parallelIdx;

    if (Number.isFinite(nextRightCardLeft)) {
      // Route a rounded orthogonal U-channel strictly inside the empty inter-column
      // gutter so overlapping arcs step across disjoint lanes without card crossings.
      const avail = Math.max(8, nextRightCardLeft - baseRight);
      const laneMod = laneIdx % 8;
      let offset: number;
      if (avail >= 40) {
        const minOff = 10;
        const maxOff = avail - 8;
        const step = (maxOff - minOff) / 7;
        offset = Math.round(minOff + laneMod * step);
      } else {
        const minOff = 5;
        const maxOff = Math.max(minOff, avail - 4);
        const stepCount = Math.max(1, Math.min(5, Math.floor((maxOff - minOff) / 3)));
        const step = (maxOff - minOff) / stepCount;
        offset = Math.round(minOff + (laneIdx % (stepCount + 1)) * step);
      }
      const channelX = baseRight + offset;
      const dir = y2 >= y1 ? 1 : -1;
      const r = Math.max(2, Math.min(8, dy / 2, Math.max(2, channelX - baseRight - 1)));
      const path =
        dy < 1
          ? `M ${x1} ${y1} H ${x2}`
          : `M ${x1} ${y1} H ${channelX - r} Q ${channelX} ${y1} ${channelX} ${y1 + dir * r} V ${y2 - dir * r} Q ${channelX} ${y2} ${channelX - r} ${y2} H ${x2}`;
      return {
        path,
        labelX: channelX + 6,
        labelY: (y1 + y2) / 2,
        maxX: channelX + 16,
      };
    }

    const cx = baseRight + Math.min(180, 34 + dy * 0.12 + laneIdx * 16);
    const dir = y2 >= y1 ? 1 : -1;
    const r = Math.max(2, Math.min(12, dy / 2, (cx - baseRight) / 2));
    const path =
      dy < 1
        ? `M ${x1} ${y1} H ${x2}`
        : `M ${x1} ${y1} H ${cx - r} Q ${cx} ${y1} ${cx} ${y1 + dir * r} V ${y2 - dir * r} Q ${cx} ${y2} ${cx - r} ${y2} H ${x2}`;
    return { path, labelX: cx + 8, labelY: (y1 + y2) / 2, maxX: cx + 20 };
  }

  const leftToRight = src.x < dst.x;
  const x1 = leftToRight ? src.x + src.width : src.x;
  const y1 = srcMidY;
  const x2 = leftToRight ? dst.x : dst.x + dst.width;
  const y2 = dstMidY;
  const dx = Math.abs(x2 - x1);
  const spread = dx < 80 ? Math.max(16, dx * 0.42) : Math.max(40, dx * 0.34);
  const archSign = parallelIdx % 2 === 0 ? -1 : 1;
  const archOffset = archSign * (26 + Math.floor(parallelIdx / 2) * 20);
  const c1x = leftToRight ? x1 + spread : x1 - spread;
  const c2x = leftToRight ? x2 - spread : x2 + spread;
  const c1y = y1 + archOffset;
  const c2y = y2 + archOffset;

  const path = `M ${x1} ${y1} C ${c1x} ${c1y}, ${c2x} ${c2y}, ${x2} ${y2}`;
  const labelX = 0.125 * x1 + 0.375 * c1x + 0.375 * c2x + 0.125 * x2;
  const labelY = 0.125 * y1 + 0.375 * c1y + 0.375 * c2y + 0.125 * y2;
  return { path, labelX, labelY, maxX: Math.max(x1, x2, c1x, c2x) };
}

function topBranchOf(tree: FeatureMindMapTree, nodeId: string): string {
  let current = nodeId;
  const seen = new Set<string>([current]);
  let parent = tree.nodes[current]?.parentId ?? null;
  while (parent && parent !== tree.rootId && !seen.has(parent)) {
    seen.add(parent);
    current = parent;
    parent = tree.nodes[current]?.parentId ?? null;
  }
  return current;
}

const ALL_LINKS_KIND_RANK: Readonly<Record<string, number>> = {
  blocks: 0,
  verifies: 1,
  implements: 2,
  extends: 3,
  depends_on: 4,
  supersedes: 5,
  documented_by: 6,
  relates_to: 7,
};

const ALL_LINKS_CAP = 22;

function relationKindRank(kind: MindMapRelationEdge["kind"]): number {
  return ALL_LINKS_KIND_RANK[kind] ?? 99;
}

/** Aggregate high-degree hub focus (`> 8` edges) and dense `all-links`
 * overlays (`> 24` edges) at top-branch level while keeping normal views 1:1. */
export function prepareVisibleRelationEdges(
  tree: FeatureMindMapTree,
  layout: MindMapLayout,
  activeFocusId: string | null,
  showAllRelations: boolean,
): readonly MindMapRelationEdge[] {
  const raw = focusedRelationEdges(layout.relationEdges, activeFocusId, showAllRelations);

  if (activeFocusId !== null && raw.length > 8) {
    const groups = new Map<string, MindMapRelationEdge[]>();
    for (const edge of raw) {
      const isOut = edge.sourceId === activeFocusId;
      const remoteId = isOut ? edge.targetId : edge.sourceId;
      const remoteBranch = topBranchOf(tree, remoteId);
      const targetEndpoint =
        remoteBranch !== activeFocusId && layout.nodeMap[remoteBranch]
          ? remoteBranch
          : remoteId;
      const key = `${isOut ? "out" : "in"}:${edge.kind}:${targetEndpoint}`;
      const list = groups.get(key) ?? [];
      list.push(edge);
      groups.set(key, list);
    }

    const result: MindMapRelationEdge[] = [];
    const pairCount = new Map<string, number>();
    const laneTracker = createSameColumnLaneTracker();
    for (const group of groups.values()) {
      if (group.length === 1) {
        result.push(group[0]);
        continue;
      }
      const sample = group[0];
      const isOut = sample.sourceId === activeFocusId;
      const remoteId = isOut ? sample.targetId : sample.sourceId;
      const remoteBranch = topBranchOf(tree, remoteId);
      const endpointId =
        remoteBranch !== activeFocusId && layout.nodeMap[remoteBranch]
          ? remoteBranch
          : remoteId;
      const sourceId = isOut ? activeFocusId : endpointId;
      const targetId = isOut ? endpointId : activeFocusId;
      const srcPos = layout.nodeMap[sourceId];
      const dstPos = layout.nodeMap[targetId];
      if (!srcPos || !dstPos) {
        result.push(...group);
        continue;
      }
      const pairKey = [sourceId, targetId].sort().join("|");
      const parallelIdx = pairCount.get(pairKey) ?? 0;
      pairCount.set(pairKey, parallelIdx + 1);
      const curve = buildRelationCurve(srcPos, dstPos, parallelIdx, layout.nodes, laneTracker);
      result.push({
        id: `bundle:${sourceId}:${sample.kind}:${targetId}`,
        sourceId,
        targetId,
        kind: sample.kind,
        label: null,
        bundleCount: group.length,
        path: curve.path,
        labelX: curve.labelX,
        labelY: curve.labelY,
      });
    }
    return result;
  }

  if (showAllRelations && activeFocusId === null && raw.length > 24) {
    const groups = new Map<string, { sourceId: string; targetId: string; edges: MindMapRelationEdge[] }>();
    for (const edge of raw) {
      const srcBranch = topBranchOf(tree, edge.sourceId);
      const dstBranch = topBranchOf(tree, edge.targetId);
      if (srcBranch === dstBranch) continue;
      if (!layout.nodeMap[srcBranch] || !layout.nodeMap[dstBranch]) continue;
      const key = `${srcBranch}->${dstBranch}`;
      const existing = groups.get(key);
      if (existing) {
        existing.edges.push(edge);
      } else {
        groups.set(key, { sourceId: srcBranch, targetId: dstBranch, edges: [edge] });
      }
    }

    const candidates = Array.from(groups.values()).map(({ sourceId, targetId, edges }) => {
      let bestEdge = edges[0];
      let bestRank = relationKindRank(bestEdge.kind);
      for (let i = 1; i < edges.length; i += 1) {
        const rank = relationKindRank(edges[i].kind);
        if (rank < bestRank) {
          bestRank = rank;
          bestEdge = edges[i];
        }
      }
      return {
        sourceId,
        targetId,
        kind: bestEdge.kind,
        kindRank: bestRank,
        label: edges.length === 1 ? bestEdge.label : null,
        bundleCount: edges.length,
      };
    });

    let selected = candidates;
    if (selected.length > ALL_LINKS_CAP) {
      const filtered = selected.filter(
        (item) =>
          !(item.bundleCount === 1 && (item.kind === "relates_to" || item.kind === "documented_by")),
      );
      selected = filtered.length > 0 ? filtered : selected;
    }

    selected.sort((a, b) => {
      const aBlocks = a.kind === "blocks" ? 0 : 1;
      const bBlocks = b.kind === "blocks" ? 0 : 1;
      if (aBlocks !== bBlocks) return aBlocks - bBlocks;
      if (b.bundleCount !== a.bundleCount) return b.bundleCount - a.bundleCount;
      if (a.kindRank !== b.kindRank) return a.kindRank - b.kindRank;
      const srcCmp = a.sourceId.localeCompare(b.sourceId);
      return srcCmp !== 0 ? srcCmp : a.targetId.localeCompare(b.targetId);
    });
    selected = selected.slice(0, ALL_LINKS_CAP);

    const result: MindMapRelationEdge[] = [];
    const pairCount = new Map<string, number>();
    const laneTracker = createSameColumnLaneTracker();
    for (const item of selected) {
      const srcPos = layout.nodeMap[item.sourceId];
      const dstPos = layout.nodeMap[item.targetId];
      if (!srcPos || !dstPos) continue;
      const pairKey = [item.sourceId, item.targetId].sort().join("|");
      const parallelIdx = pairCount.get(pairKey) ?? 0;
      pairCount.set(pairKey, parallelIdx + 1);
      const curve = buildRelationCurve(srcPos, dstPos, parallelIdx, layout.nodes, laneTracker);
      result.push({
        id: `domain-bundle:${item.sourceId}:${item.kind}:${item.targetId}`,
        sourceId: item.sourceId,
        targetId: item.targetId,
        kind: item.kind,
        label: item.label,
        bundleCount: item.bundleCount,
        path: curve.path,
        labelX: curve.labelX,
        labelY: curve.labelY,
      });
    }
    return result;
  }

  return raw;
}

/** Stable identity of a mind-map graph: changes only when the user switches
 * mission, changes grouping mode, or the mission's mapping source changes —
 * NOT on live poll/data refreshes of the same mission. */
export function mindMapGraphIdentity(
  mission: FeatureMission,
  tree: FeatureMindMapTree,
): string {
  return `${mission.id}:${tree.effectiveGrouping}:${mission.mapping.kind}:${mission.mapping.path ?? ""}`;
}

/** Reconcile expanded branch IDs when `tree` rebuilds:
 * - On a real graph-identity change (new mission, grouping, or mapping),
 *   reset to `defaultExpandedIds(nextTree)`.
 * - On a same-graph poll/data refresh, preserve every expanded ID that still
 *   exists in `nextTree.nodes` (returning `prevExpanded` unchanged when all
 *   IDs survive, so React avoids unnecessary state churn). */
export function reconcileExpandedIds(
  prevExpanded: ReadonlySet<string>,
  nextTree: FeatureMindMapTree,
  prevGraphIdentity: string | null,
  nextGraphIdentity: string,
): Set<string> {
  if (prevGraphIdentity !== nextGraphIdentity) {
    return defaultExpandedIds(nextTree);
  }
  let allExist = true;
  for (const id of prevExpanded) {
    if (!nextTree.nodes[id]) {
      allExist = false;
      break;
    }
  }
  if (allExist) {
    return prevExpanded instanceof Set ? prevExpanded : new Set(prevExpanded);
  }
  const kept = new Set<string>();
  for (const id of prevExpanded) {
    if (nextTree.nodes[id]) kept.add(id);
  }
  if (kept.size === 0 && prevExpanded.size > 0) {
    return defaultExpandedIds(nextTree);
  }
  return kept;
}

/** Whether a tree rebuild should automatically re-fit zoom/pan. Only true when
 * the graph identity genuinely changed, never on a same-graph poll refresh. */
export function shouldAutoFitOnRefresh(
  prevGraphIdentity: string | null,
  nextGraphIdentity: string,
): boolean {
  return prevGraphIdentity !== nextGraphIdentity;
}

/** Whether opening/closing the inspector drawer should auto-fit the canvas:
 * skip once the user has manually zoomed or panned the viewport. */
export function shouldAutoFitOnInspectorToggle(userTransformed: boolean): boolean {
  return !userTransformed;
}
