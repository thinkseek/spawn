// Pure TypeScript mind-map tree, typed-relation graph, bidirectional file
// index, validation, search, and deterministic left-to-right layout engine.
//
// Zero React or DOM imports so every function is 100% testable under
// `node --test`. Never derives or mutates feature states: every state comes
// straight from the server's Feature read model.


import { RELATION_KINDS, type RelationKind } from "./features.ts";
import { buildRelationCurve, createSameColumnLaneTracker } from "./features-graph/layout.ts";
import { ancestorsOf, isHierarchyRedundantRelation, searchMindMap } from "./features-graph/tree.ts";
import {
  type FeatureMindMapTree,
  type LayoutOptions,
  type MindMapHierarchyEdge,
  type MindMapLayout,
  type MindMapNodeKind,
  type MindMapRelationEdge,
  type MindMapTreeNode,
  type PositionedMindMapNode,
} from "./features-graph/types.ts";

// Types
export { RELATION_META } from "./features-graph/types.ts";
export type { BuildTreeOptions, FeatureMindMapTree, FileIndex, GraphGroupingMode,
  GraphValidationIssue, IncomingRelation, LayoutOptions, MindMapHierarchyEdge, MindMapLayout,
  MindMapNodeKind, MindMapRelationEdge, MindMapTreeNode, OutgoingRelation, PositionedMindMapNode,
  RelationIndex, RelationMeta, ValidationIssueKind } from "./features-graph/types.ts";

// Edges
export { buildFileIndex, buildRelationIndex, getSharedCoOwners, validateFeatureGraph } from "./features-graph/edges.ts";

// Tree
export { allBranchIds, ancestorsOf, buildFeatureMindMapTree, defaultExpandedIds,
  isHierarchyRedundantRelation, searchMindMap, selectVisibleRelationLabels, summarizeFeatureLinks } from "./features-graph/tree.ts";

// Layout
export { mindMapGraphIdentity, prepareVisibleRelationEdges, reconcileExpandedIds,
  shouldAutoFitOnInspectorToggle, shouldAutoFitOnRefresh } from "./features-graph/layout.ts";

// Viewport
export { MIND_MAP_MAX_ZOOM, MIND_MAP_MIN_ZOOM, NO_GESTURES, TAP_SLOP, gestureEnd,
  gesturePointerDown, gesturePointerMove, gesturePointerUp, mindMapEscapeAction, moveViewport,
  wheelZoomFactor } from "./features-graph/viewport.ts";
export type { CanvasGesture, CanvasGestures, CanvasGrip, CanvasHold, CanvasPoint, CanvasPointer,
  CanvasPointers, CanvasView, MindMapEscapeAction, MindMapViewport, PointerDevice } from "./features-graph/viewport.ts";

// Spine
export { buildActiveSpineModel, mindMapNodeTitle, spineEdgeLabel, spineLinkText,
  spineWorkSignalText } from "./features-graph/spine.ts";
export type { ActiveSpineModel, ActiveSpineNode, ActiveSpineSummary, DependencyEdgeKind,
  SpineDependencyLink, SpineDependencyNode, SpineWorkSignal } from "./features-graph/spine.ts";

// Canvas
export { focusedRelationEdges, revealViewport, visibleCanvasRect } from "./features-graph/canvas.ts";
export type { CanvasRect } from "./features-graph/canvas.ts";


const NODE_DIMENSIONS: Record<MindMapNodeKind, { width: number; height: number }> = {
  mission: { width: 268, height: 84 },
  cluster: { width: 252, height: 88 },
  feature: { width: 272, height: 108 },
};

const COL_GAP = 92;
const LEAF_COL_GAP = 64;
const ROW_GAP = 16;
const PADDING = 48;

function buildHierarchyElbowPath(
  parentAnchorX: number,
  parentAnchorY: number,
  childAnchorX: number,
  childAnchorY: number,
): string {
  const dy = childAnchorY - parentAnchorY;
  if (Math.abs(dy) < 1) {
    return `M ${parentAnchorX} ${parentAnchorY} H ${childAnchorX}`;
  }
  const trunkX = Math.round(parentAnchorX + COL_GAP * 0.44);
  const dir = dy > 0 ? 1 : -1;
  const r = Math.max(
    2,
    Math.min(10, Math.abs(dy) / 2, (trunkX - parentAnchorX) / 2, (childAnchorX - trunkX) / 2),
  );
  return `M ${parentAnchorX} ${parentAnchorY} H ${trunkX - r} Q ${trunkX} ${parentAnchorY} ${trunkX} ${parentAnchorY + dir * r} V ${childAnchorY - dir * r} Q ${trunkX} ${childAnchorY} ${trunkX + r} ${childAnchorY} H ${childAnchorX}`;
}

function buildLeafGridCol1Path(
  parentAnchorX: number,
  parentAnchorY: number,
  busY: number,
  gutterX: number,
  childAnchorX: number,
  childAnchorY: number,
): string {
  const trunkX = Math.round(parentAnchorX + COL_GAP * 0.44);
  const segments: string[] = [`M ${parentAnchorX} ${parentAnchorY}`];
  const dy1 = busY - parentAnchorY;
  if (Math.abs(dy1) < 2) {
    segments.push(`H ${gutterX}`);
  } else {
    const dir1 = dy1 > 0 ? 1 : -1;
    const r1 = Math.max(
      2,
      Math.min(8, Math.abs(dy1) / 2, (trunkX - parentAnchorX) / 2, (gutterX - trunkX) / 2),
    );
    segments.push(`H ${trunkX - r1}`);
    segments.push(`Q ${trunkX} ${parentAnchorY} ${trunkX} ${parentAnchorY + dir1 * r1}`);
    segments.push(`V ${busY - dir1 * r1}`);
    segments.push(`Q ${trunkX} ${busY} ${trunkX + r1} ${busY}`);
  }

  const dy2 = childAnchorY - busY;
  if (Math.abs(dy2) < 2) {
    segments.push(`H ${childAnchorX}`);
  } else {
    const dir2 = dy2 > 0 ? 1 : -1;
    const r2 = Math.max(
      2,
      Math.min(6, Math.abs(dy2) / 2, (gutterX - trunkX) / 2, (childAnchorX - gutterX) / 2),
    );
    segments.push(`H ${gutterX - r2}`);
    segments.push(`Q ${gutterX} ${busY} ${gutterX} ${busY + dir2 * r2}`);
    segments.push(`V ${childAnchorY - dir2 * r2}`);
    segments.push(`Q ${gutterX} ${childAnchorY} ${gutterX + r2} ${childAnchorY}`);
    segments.push(`H ${childAnchorX}`);
  }
  return segments.join(" ");
}

function canUseLeafGrid(
  node: MindMapTreeNode,
  tree: FeatureMindMapTree,
  effectiveExpanded: ReadonlySet<string>,
): boolean {
  if (node.children.length < 4) return false;
  return node.children.every((childId) => {
    const child = tree.nodes[childId];
    return (
      child !== undefined &&
      child.nodeKind === "feature" &&
      (!effectiveExpanded.has(childId) || child.children.length === 0)
    );
  });
}

/** Compute deterministic left-to-right mind-map coordinates, compact 2-column
 * leaf sub-grids, orthogonal trunk connectors, and zero-crossing relation arcs. */
export function layoutMindMap(
  tree: FeatureMindMapTree,
  options: LayoutOptions,
): MindMapLayout {
  const searchQuery = options.searchQuery?.trim() ?? "";
  const { matchedIds, ancestorIds } = searchMindMap(tree, searchQuery);
  const hasSearch = searchQuery.length > 0;
  const highlightIds = options.highlightIds ?? null;
  const hasHighlight = highlightIds !== null;
  const highlightAncestors = new Set<string>();
  if (highlightIds) {
    for (const id of highlightIds) {
      if (!tree.nodes[id]) continue;
      for (const anc of ancestorsOf(tree, id)) highlightAncestors.add(anc);
    }
  }

  const effectiveExpanded = new Set<string>(options.expandedIds);
  for (const ancestorId of ancestorIds) {
    effectiveExpanded.add(ancestorId);
  }

  const subtreeHeights = new Map<string, number>();

  function measure(nodeId: string): number {
    const node = tree.nodes[nodeId];
    const dim = NODE_DIMENSIONS[node.nodeKind];
    const isExpanded = effectiveExpanded.has(nodeId) && node.children.length > 0;
    if (!isExpanded) {
      subtreeHeights.set(nodeId, dim.height);
      return dim.height;
    }
    if (canUseLeafGrid(node, tree, effectiveExpanded)) {
      for (const childId of node.children) {
        subtreeHeights.set(childId, NODE_DIMENSIONS.feature.height);
      }
      const rows = Math.ceil(node.children.length / 2);
      const gridHeight = rows * NODE_DIMENSIONS.feature.height + Math.max(0, rows - 1) * ROW_GAP;
      const height = Math.max(dim.height, gridHeight);
      subtreeHeights.set(nodeId, height);
      return height;
    }
    let total = 0;
    for (let i = 0; i < node.children.length; i += 1) {
      if (i > 0) total += ROW_GAP;
      total += measure(node.children[i]);
    }
    const height = Math.max(dim.height, total);
    subtreeHeights.set(nodeId, height);
    return height;
  }

  const root = tree.nodes[tree.rootId];
  if (!root) {
    return {
      nodes: [],
      nodeMap: {},
      hierarchyEdges: [],
      relationEdges: [],
      hiddenRelationCount: 0,
      bounds: { x: 0, y: 0, width: 600, height: 300 },
      width: 600,
      height: 300,
      matchedIds,
      totalVisibleFeatures: 0,
    };
  }

  // On portrait screens keep the whole map flowing vertically: a folded map
  // uses a symmetrical two-column spine, and opening any branch switches to
  // a bounded vertical tree instead of snapping into a wide horizontal strip.
  const usePortrait = Boolean(options.portrait) && effectiveExpanded.has(tree.rootId) && root.children.length > 0;
  const portraitOverview = usePortrait && canUseLeafGrid(root, tree, effectiveExpanded);
  const compactCard = { width: 224, height: 84 };
  const halfGutter = 16;
  const portraitExpandedSpan = 360;
  const portraitExpandedRight = PADDING + portraitExpandedSpan;
  const totalTreeHeight = usePortrait ? 0 : measure(tree.rootId);
  const positioned: PositionedMindMapNode[] = [];
  const nodeMap: Record<string, PositionedMindMapNode> = {};
  const hierarchyEdges: MindMapHierarchyEdge[] = [];
  let maxX = PADDING;
  let maxY = PADDING;
  let totalVisibleFeatures = 0;

  function recordNode(
    nodeId: string,
    x: number,
    y: number,
    width: number,
    height: number,
    compact: boolean,
  ): { node: MindMapTreeNode; expanded: boolean } {
    const node = tree.nodes[nodeId];
    const hasChildren = node.children.length > 0;
    const expanded = hasChildren && effectiveExpanded.has(nodeId);
    const collapsedCount = hasChildren && !expanded ? node.descendantCount : 0;
    const inSearch = !hasSearch || matchedIds.has(nodeId) || ancestorIds.has(nodeId);
    const inHighlight =
      !hasHighlight || nodeId === tree.rootId || highlightIds.has(nodeId) || highlightAncestors.has(nodeId);
    const isMatch = (hasSearch && matchedIds.has(nodeId)) || (hasHighlight && highlightIds.has(nodeId));
    const isDimmed = !inSearch || !inHighlight;

    const entry: PositionedMindMapNode = {
      id: nodeId,
      compact,
      node,
      x,
      y,
      width,
      height,
      expanded,
      hasChildren,
      collapsedCount,
      isMatch,
      isDimmed,
    };
    positioned.push(entry);
    nodeMap[nodeId] = entry;
    if (node.nodeKind === "feature") totalVisibleFeatures += 1;
    maxX = Math.max(maxX, x + width);
    maxY = Math.max(maxY, y + height);
    return { node, expanded };
  }

  function placePortrait(nodeId: string, x: number, topY: number, width: number): number {
    const isRoot = nodeId === tree.rootId;
    const portraitCardH = 72;
    const portraitRowGap = 10;
    const h = isRoot ? NODE_DIMENSIONS.mission.height : portraitCardH;
    const { node, expanded } = recordNode(nodeId, x, topY, width, h, !isRoot);
    const bottom = topY + h;
    if (!expanded) return bottom;

    const allChildrenFolded =
      node.children.length >= 2 &&
      width >= 380 &&
      node.children.every((cid) => {
        const c = tree.nodes[cid];
        return c !== undefined && (!effectiveExpanded.has(cid) || c.children.length === 0);
      });
    if (allChildrenFolded) {
      const subGutter = 12;
      const colW = Math.floor((width - subGutter) / 2);
      const center = x + width / 2;
      let subBottom = bottom;
      node.children.forEach((cid, index) => {
        const rowY = bottom + 16 + Math.floor(index / 2) * (portraitCardH + portraitRowGap);
        const isRight = index % 2 === 1;
        const edgeX = isRight ? x + colW + subGutter : x + colW;
        const cardX = isRight ? edgeX : x;
        subBottom = Math.max(subBottom, placePortrait(cid, cardX, rowY, colW));
        hierarchyEdges.push({
          id: `hier:${nodeId}->${cid}`,
          sourceId: nodeId,
          targetId: cid,
          path: `M ${center} ${bottom} V ${rowY + portraitCardH / 2} H ${edgeX}`,
        });
      });
      return subBottom;
    }

    const railX = x + 10;
    const childX = x + 20;
    const childW = Math.max(compactCard.width, portraitExpandedRight - childX);
    let cursorY = bottom + portraitRowGap;
    for (const cid of node.children) {
      const childMidY = cursorY + portraitCardH / 2;
      const nextBottom = placePortrait(cid, childX, cursorY, childW);
      hierarchyEdges.push({
        id: `hier:${nodeId}->${cid}`,
        sourceId: nodeId,
        targetId: cid,
        path: `M ${railX} ${bottom} V ${childMidY} H ${childX}`,
      });
      cursorY = nextBottom + portraitRowGap;
    }
    return cursorY - portraitRowGap;
  }

  function place(nodeId: string, x: number, topY: number): void {
    const node = tree.nodes[nodeId];
    const compact = portraitOverview && nodeId !== tree.rootId;
    const dim = compact ? compactCard : NODE_DIMENSIONS[node.nodeKind];
    const bandHeight = subtreeHeights.get(nodeId) ?? dim.height;
    const y = topY + (bandHeight - dim.height) / 2;
    const { expanded } = recordNode(nodeId, x, y, dim.width, dim.height, compact);

    if (expanded && portraitOverview) {
      const center = x + dim.width / 2;
      const bottom = y + dim.height;
      node.children.forEach((id, index) => {
        const rowY = bottom + 24 + Math.floor(index / 2) * (compactCard.height + ROW_GAP);
        const edgeX = center + (index % 2 ? halfGutter : -halfGutter);
        place(id, index % 2 ? edgeX : edgeX - compactCard.width, rowY);
        hierarchyEdges.push({
          id: `hier:${nodeId}->${id}`,
          sourceId: nodeId,
          targetId: id,
          path: `M ${center} ${bottom} V ${rowY + compactCard.height / 2} H ${edgeX}`,
        });
      });
      return;
    }

    if (expanded) {
      const childX = x + dim.width + COL_GAP;
      const parentAnchorX = x + dim.width;
      const parentAnchorY = y + dim.height / 2;

      if (canUseLeafGrid(node, tree, effectiveExpanded)) {
        const leafDim = NODE_DIMENSIONS.feature;
        const rows = Math.ceil(node.children.length / 2);
        const gridHeight = rows * leafDim.height + Math.max(0, rows - 1) * ROW_GAP;
        const startY = topY + (bandHeight - gridHeight) / 2;
        const col1X = childX + leafDim.width + LEAF_COL_GAP;
        const gutterX = col1X - Math.round(LEAF_COL_GAP / 2);

        for (let row = 0; row < rows; row += 1) {
          const rowY = startY + row * (leafDim.height + ROW_GAP);
          const leftChildId = node.children[row * 2];
          if (leftChildId) {
            place(leftChildId, childX, rowY);
            const leftPos = nodeMap[leftChildId];
            hierarchyEdges.push({
              id: `hier:${nodeId}->${leftChildId}`,
              sourceId: nodeId,
              targetId: leftChildId,
              path: buildHierarchyElbowPath(
                parentAnchorX,
                parentAnchorY,
                leftPos.x,
                leftPos.y + leftPos.height / 2,
              ),
            });
          }

          const rightChildId = node.children[row * 2 + 1];
          if (rightChildId) {
            place(rightChildId, col1X, rowY);
            const rightPos = nodeMap[rightChildId];
            const busY = rowY - Math.round(ROW_GAP / 2);
            hierarchyEdges.push({
              id: `hier:${nodeId}->${rightChildId}`,
              sourceId: nodeId,
              targetId: rightChildId,
              path: buildLeafGridCol1Path(
                parentAnchorX,
                parentAnchorY,
                busY,
                gutterX,
                rightPos.x,
                rightPos.y + rightPos.height / 2,
              ),
            });
          }
        }
        return;
      }

      let childrenTotalHeight = 0;
      for (let i = 0; i < node.children.length; i += 1) {
        if (i > 0) childrenTotalHeight += ROW_GAP;
        childrenTotalHeight += subtreeHeights.get(node.children[i]) ?? 0;
      }
      let cursorY = topY + (bandHeight - childrenTotalHeight) / 2;

      for (const childId of node.children) {
        const childBand = subtreeHeights.get(childId) ?? 0;
        place(childId, childX, cursorY);
        const childPos = nodeMap[childId];
        const childAnchorX = childPos.x;
        const childAnchorY = childPos.y + childPos.height / 2;
        hierarchyEdges.push({
          id: `hier:${nodeId}->${childId}`,
          sourceId: nodeId,
          targetId: childId,
          path: buildHierarchyElbowPath(
            parentAnchorX,
            parentAnchorY,
            childAnchorX,
            childAnchorY,
          ),
        });
        cursorY += childBand + ROW_GAP;
      }
    }
  }

  if (usePortrait && !portraitOverview) {
    placePortrait(tree.rootId, PADDING, PADDING, portraitExpandedSpan);
  } else {
    const rootOffset = portraitOverview ? compactCard.width + halfGutter - NODE_DIMENSIONS.mission.width / 2 : 0;
    place(tree.rootId, PADDING + rootOffset, PADDING);
  }

  // Build curved directed typed-relation overlay edges between visible feature nodes,
  // excluding `contains` links that already duplicate the hierarchy tree trunk.
  const activeKinds = options.activeRelationKinds ?? new Set<RelationKind>(RELATION_KINDS);
  const relationEdges: MindMapRelationEdge[] = [];
  let hiddenRelationCount = 0;
  let maxArcX = maxX;

  if (options.relationIndex) {
    const pairCount = new Map<string, number>();
    const rawLaneTracker = createSameColumnLaneTracker();
    for (const [sourceId, rels] of Object.entries(options.relationIndex.outgoing)) {
      for (const rel of rels) {
        if (!activeKinds.has(rel.kind)) continue;
        if (isHierarchyRedundantRelation(tree, sourceId, rel)) continue;
        const src = nodeMap[sourceId];
        const dst = nodeMap[rel.target];
        if (!src || !dst) {
          hiddenRelationCount += 1;
          continue;
        }
        const pairKey = [sourceId, rel.target].sort().join("|");
        const parallelIdx = pairCount.get(pairKey) ?? 0;
        pairCount.set(pairKey, parallelIdx + 1);

        const curve = buildRelationCurve(src, dst, parallelIdx, positioned, rawLaneTracker);
        maxArcX = Math.max(maxArcX, curve.maxX);
        relationEdges.push({
          id: `rel:${sourceId}:${rel.kind}:${rel.target}`,
          sourceId,
          targetId: rel.target,
          kind: rel.kind,
          label: rel.label,
          path: curve.path,
          labelX: curve.labelX,
          labelY: curve.labelY,
        });
      }
    }
  }

  return {
    nodes: positioned,
    nodeMap,
    hierarchyEdges,
    relationEdges,
    hiddenRelationCount,
    bounds: { x: PADDING, y: PADDING, width: maxX - PADDING, height: maxY - PADDING },
    width: Math.max(maxArcX + PADDING + 40, 680),
    height: Math.max(totalTreeHeight + PADDING * 2, maxY + PADDING, 360),
    matchedIds,
    totalVisibleFeatures,
  };
}
