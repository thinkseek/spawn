import type { FeatureMission } from "../features.ts";
import { focusedRelationEdges } from "./canvas.ts";
import { defaultExpandedIds } from "./tree.ts";
import type {
  FeatureMindMapTree,
  MindMapLayout,
  MindMapRelationEdge,
  PositionedMindMapNode,
} from "./types.ts";

type SameColumnLaneTracker = {
  allocate(gutterKey: string, y1: number, y2: number, maxLanes?: number): number;
};

export function createSameColumnLaneTracker(): SameColumnLaneTracker {
  const map = new Map<string, Array<Array<[number, number]>>>();
  return {
    allocate(gutterKey, y1, y2, maxLanes = 8) {
      const lo = Math.min(y1, y2) - 4;
      const hi = Math.max(y1, y2) + 4;
      const lanes = map.get(gutterKey) ?? [];
      if (!map.has(gutterKey)) map.set(gutterKey, lanes);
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
      let best = 0;
      let bestOv = Infinity;
      lanes.forEach((lane, i) => {
        const ov = lane.filter(([a, b]) => lo < b && hi > a).length;
        if (ov < bestOv) {
          bestOv = ov;
          best = i;
        }
      });
      lanes[best].push([lo, hi]);
      return best;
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
  const y1 = src.y + src.height / 2;
  const y2 = dst.y + dst.height / 2;
  const overlapsX = src.x < dst.x + dst.width && dst.x < src.x + src.width;
  if (Math.abs(src.x - dst.x) < 20 || overlapsX) {
    const x1 = src.x + src.width;
    const x2 = dst.x + dst.width;
    const baseRight = Math.max(x1, x2);
    const dy = Math.abs(y2 - y1);
    let nextLeft = Infinity;
    for (const o of allNodes) {
      if (o.id !== src.id && o.id !== dst.id && o.x >= baseRight + 4 && o.x < nextLeft)
        nextLeft = o.x;
    }
    const key = Number.isFinite(nextLeft)
      ? `${Math.round(baseRight)}:${Math.round(nextLeft)}`
      : `${Math.round(baseRight)}:open`;
    const lane = laneTracker ? laneTracker.allocate(key, y1, y2, 8) : parallelIdx;
    const dir = y2 >= y1 ? 1 : -1;
    let cx: number;
    let maxR: number;
    let labelPad: number;
    let maxPad: number;
    if (Number.isFinite(nextLeft)) {
      const avail = Math.max(8, nextLeft - baseRight);
      const offset =
        avail >= 40
          ? Math.round(10 + (lane % 8) * ((avail - 18) / 7))
          : (() => {
              const maxOff = Math.max(5, avail - 4);
              const steps = Math.max(1, Math.min(5, Math.floor((maxOff - 5) / 3)));
              return Math.round(5 + (lane % (steps + 1)) * ((maxOff - 5) / steps));
            })();
      cx = baseRight + offset;
      maxR = Math.min(8, Math.max(2, cx - baseRight - 1));
      labelPad = 6;
      maxPad = 16;
    } else {
      cx = baseRight + Math.min(180, 34 + dy * 0.12 + lane * 16);
      maxR = Math.min(12, (cx - baseRight) / 2);
      labelPad = 8;
      maxPad = 20;
    }
    const r = Math.max(2, Math.min(maxR, dy / 2));
    const path =
      dy < 1
        ? `M ${x1} ${y1} H ${x2}`
        : `M ${x1} ${y1} H ${cx - r} Q ${cx} ${y1} ${cx} ${y1 + dir * r} V ${y2 - dir * r} Q ${cx} ${y2} ${cx - r} ${y2} H ${x2}`;
    return { path, labelX: cx + labelPad, labelY: (y1 + y2) / 2, maxX: cx + maxPad };
  }

  const ltr = src.x < dst.x;
  const x1 = ltr ? src.x + src.width : src.x;
  const x2 = ltr ? dst.x : dst.x + dst.width;
  const dx = Math.abs(x2 - x1);
  const spread = dx < 80 ? Math.max(16, dx * 0.42) : Math.max(40, dx * 0.34);
  const arch = (parallelIdx % 2 === 0 ? -1 : 1) * (26 + Math.floor(parallelIdx / 2) * 20);
  const c1x = ltr ? x1 + spread : x1 - spread;
  const c2x = ltr ? x2 - spread : x2 + spread;
  const c1y = y1 + arch;
  const c2y = y2 + arch;
  return {
    path: `M ${x1} ${y1} C ${c1x} ${c1y}, ${c2x} ${c2y}, ${x2} ${y2}`,
    labelX: 0.125 * x1 + 0.375 * c1x + 0.375 * c2x + 0.125 * x2,
    labelY: 0.125 * y1 + 0.375 * c1y + 0.375 * c2y + 0.125 * y2,
    maxX: Math.max(x1, x2, c1x, c2x),
  };
}

function topBranchOf(tree: FeatureMindMapTree, nodeId: string): string {
  let cur = nodeId;
  const seen = new Set([cur]);
  for (
    let p = tree.nodes[cur]?.parentId ?? null;
    p && p !== tree.rootId && !seen.has(p);
    p = tree.nodes[cur]?.parentId ?? null
  ) {
    seen.add(p);
    cur = p;
  }
  return cur;
}

const ALL_LINKS_RANK: Readonly<Record<string, number>> = {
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

export function prepareVisibleRelationEdges(
  tree: FeatureMindMapTree,
  layout: MindMapLayout,
  activeFocusId: string | null,
  showAllRelations: boolean,
): readonly MindMapRelationEdge[] {
  const raw = focusedRelationEdges(layout.relationEdges, activeFocusId, showAllRelations);

  if (activeFocusId !== null && raw.length > 8) {
    const groups = new Map<string, MindMapRelationEdge[]>();
    const endpoint = (e: MindMapRelationEdge) => {
      const isOut = e.sourceId === activeFocusId;
      const remote = isOut ? e.targetId : e.sourceId;
      const branch = topBranchOf(tree, remote);
      return { isOut, ep: branch !== activeFocusId && layout.nodeMap[branch] ? branch : remote };
    };
    for (const e of raw) {
      const { isOut, ep } = endpoint(e);
      const key = `${isOut ? "out" : "in"}:${e.kind}:${ep}`;
      const list = groups.get(key) ?? [];
      list.push(e);
      groups.set(key, list);
    }
    const out: MindMapRelationEdge[] = [];
    const pairCount = new Map<string, number>();
    const laneTracker = createSameColumnLaneTracker();
    for (const group of groups.values()) {
      if (group.length === 1) {
        out.push(group[0]);
        continue;
      }
      const s = group[0];
      const { isOut, ep } = endpoint(s);
      const sourceId = isOut ? activeFocusId : ep;
      const targetId = isOut ? ep : activeFocusId;
      const sp = layout.nodeMap[sourceId];
      const dp = layout.nodeMap[targetId];
      if (!sp || !dp) {
        out.push(...group);
        continue;
      }
      const pk = [sourceId, targetId].sort().join("|");
      const idx = pairCount.get(pk) ?? 0;
      pairCount.set(pk, idx + 1);
      const c = buildRelationCurve(sp, dp, idx, layout.nodes, laneTracker);
      out.push({
        id: `bundle:${sourceId}:${s.kind}:${targetId}`,
        sourceId,
        targetId,
        kind: s.kind,
        label: null,
        bundleCount: group.length,
        path: c.path,
        labelX: c.labelX,
        labelY: c.labelY,
      });
    }
    return out;
  }

  if (showAllRelations && activeFocusId === null && raw.length > 24) {
    const groups = new Map<
      string,
      { sourceId: string; targetId: string; edges: MindMapRelationEdge[] }
    >();
    for (const e of raw) {
      const sb = topBranchOf(tree, e.sourceId);
      const db = topBranchOf(tree, e.targetId);
      if (sb === db || !layout.nodeMap[sb] || !layout.nodeMap[db]) continue;
      const key = `${sb}->${db}`;
      const g = groups.get(key);
      if (g) g.edges.push(e);
      else groups.set(key, { sourceId: sb, targetId: db, edges: [e] });
    }
    let selected = Array.from(groups.values()).map(({ sourceId, targetId, edges }) => {
      const best = edges.reduce((a, b) =>
        (ALL_LINKS_RANK[b.kind] ?? 99) < (ALL_LINKS_RANK[a.kind] ?? 99) ? b : a,
      );
      return {
        sourceId,
        targetId,
        kind: best.kind,
        kindRank: ALL_LINKS_RANK[best.kind] ?? 99,
        label: edges.length === 1 ? best.label : null,
        bundleCount: edges.length,
      };
    });
    if (selected.length > ALL_LINKS_CAP) {
      const filtered = selected.filter(
        (i) => !(i.bundleCount === 1 && (i.kind === "relates_to" || i.kind === "documented_by")),
      );
      if (filtered.length) selected = filtered;
    }
    selected = selected
      .sort(
        (a, b) =>
          (a.kind === "blocks" ? 0 : 1) - (b.kind === "blocks" ? 0 : 1) ||
          b.bundleCount - a.bundleCount ||
          a.kindRank - b.kindRank ||
          a.sourceId.localeCompare(b.sourceId) ||
          a.targetId.localeCompare(b.targetId),
      )
      .slice(0, ALL_LINKS_CAP);

    const out: MindMapRelationEdge[] = [];
    const pairCount = new Map<string, number>();
    const laneTracker = createSameColumnLaneTracker();
    for (const i of selected) {
      const sp = layout.nodeMap[i.sourceId];
      const dp = layout.nodeMap[i.targetId];
      if (!sp || !dp) continue;
      const pk = [i.sourceId, i.targetId].sort().join("|");
      const idx = pairCount.get(pk) ?? 0;
      pairCount.set(pk, idx + 1);
      const c = buildRelationCurve(sp, dp, idx, layout.nodes, laneTracker);
      out.push({
        id: `domain-bundle:${i.sourceId}:${i.kind}:${i.targetId}`,
        sourceId: i.sourceId,
        targetId: i.targetId,
        kind: i.kind,
        label: i.label,
        bundleCount: i.bundleCount,
        path: c.path,
        labelX: c.labelX,
        labelY: c.labelY,
      });
    }
    return out;
  }

  return raw;
}

export const mindMapGraphIdentity = (mission: FeatureMission, tree: FeatureMindMapTree): string =>
  `${mission.id}:${tree.effectiveGrouping}:${mission.mapping.kind}:${mission.mapping.path ?? ""}`;

export function reconcileExpandedIds(
  prevExpanded: ReadonlySet<string>,
  nextTree: FeatureMindMapTree,
  prevGraphIdentity: string | null,
  nextGraphIdentity: string,
): Set<string> {
  if (prevGraphIdentity !== nextGraphIdentity) return defaultExpandedIds(nextTree);
  const kept = new Set<string>();
  let allExist = true;
  for (const id of prevExpanded) {
    if (nextTree.nodes[id]) kept.add(id);
    else allExist = false;
  }
  if (allExist) return prevExpanded instanceof Set ? prevExpanded : kept;
  return kept.size === 0 && prevExpanded.size > 0 ? defaultExpandedIds(nextTree) : kept;
}

export const shouldAutoFitOnRefresh = (prev: string | null, next: string): boolean => prev !== next;
export const shouldAutoFitOnInspectorToggle = (userTransformed: boolean): boolean =>
  !userTransformed;
