// Deterministic feature mind-map tree construction, expansion helpers, and
// search.

import {
  FEATURE_TRUTH_KINDS,
  STATES,
  STATE_INFO,
  emptySingleTruthCounts,
  type Feature,
  type FeatureMission,
  type RelationKind,
} from "../features.ts";
import {
  emptyStateCounts,
  extractTopic,
  firstLine,
  rangeLabel,
  sortFeaturesDeterministically,
} from "./edges.ts";
import {
  type BuildTreeOptions,
  type FeatureMindMapTree,
  type MindMapRelationEdge,
  type MindMapTreeNode,
  type RelationIndex,
} from "./types.ts";

/** Construct a deterministic hierarchical Mind Map tree for any mission:
 * - Preserves explicit `parent` hierarchies.
 * - Automatically organizes dense flat objective missions (like 189 objectives)
 *   into clean domain/topic or state branches, with objective-range sub-branches
 *   whenever a flat branch exceeds `maxDirectChildren` (default 12). */
export function buildFeatureMindMapTree(
  mission: FeatureMission,
  options: BuildTreeOptions = {},
): FeatureMindMapTree {
  const maxDirectChildren = Math.max(4, options.maxDirectChildren ?? 12);
  const groupingMode = options.groupingMode ?? "auto";
  const rootId = `mission:${mission.id}`;
  const nodes: Record<string, MindMapTreeNode> = {};

  nodes[rootId] = {
    id: rootId,
    nodeKind: "mission",
    title: firstLine(mission.text) || `Mission #${mission.id}`,
    subtitle: `mission #${mission.id} · ${mission.features.length} capabilities`,
    feature: null,
    stateCounts: emptyStateCounts(),
    truthCounts: emptySingleTruthCounts(),
    totalFeatures: 0,
    totalFiles: 0,
    descendantCount: 0,
    children: [],
    parentId: null,
    depth: 0,
  };

  const byId = new Map<string, Feature>(mission.features.map((f) => [f.id, f]));

  // Determine valid non-cyclic parent links.
  const validParent = new Map<string, string>();
  for (const feature of mission.features) {
    if (feature.parent && feature.parent !== feature.id && byId.has(feature.parent)) {
      validParent.set(feature.id, feature.parent);
    }
  }
  // Break any cycle defensively so tree construction always terminates.
  for (const id of [...validParent.keys()].sort()) {
    const visited = new Set<string>([id]);
    let cur = validParent.get(id);
    while (cur !== undefined) {
      if (visited.has(cur)) {
        validParent.delete(id);
        break;
      }
      visited.add(cur);
      cur = validParent.get(cur);
    }
  }

  const hasExplicitHierarchy = validParent.size > 0;

  // Build feature nodes upfront.
  for (const feature of mission.features) {
    nodes[feature.id] = {
      id: feature.id,
      nodeKind: "feature",
      title: feature.title,
      subtitle: feature.id,
      feature,
      stateCounts: emptyStateCounts(),
      truthCounts: emptySingleTruthCounts(),
      totalFeatures: 1,
      totalFiles: feature.files.length,
      descendantCount: 0,
      children: [],
      parentId: null,
      depth: 1,
    };
  }

  // Attach explicit parent -> child edges among features.
  const rootFeatures: Feature[] = [];
  for (const feature of sortFeaturesDeterministically(mission.features)) {
    const parentId = validParent.get(feature.id);
    if (parentId) {
      nodes[parentId].children.push(feature.id);
      nodes[feature.id].parentId = parentId;
    } else {
      rootFeatures.push(feature);
    }
  }

  const attachWithRangeFolding = (
    parentId: string,
    features: Feature[],
    clusterPrefix: string,
  ): void => {
    const ordered = sortFeaturesDeterministically(features);
    if (ordered.length <= maxDirectChildren) {
      for (const f of ordered) {
        nodes[parentId].children.push(f.id);
        nodes[f.id].parentId = parentId;
      }
      return;
    }
    const chunkCount = Math.ceil(ordered.length / maxDirectChildren);
    for (let index = 0; index < chunkCount; index += 1) {
      const slice = ordered.slice(index * maxDirectChildren, (index + 1) * maxDirectChildren);
      const subId = `${clusterPrefix}:range-${index + 1}`;
      nodes[subId] = {
        id: subId,
        nodeKind: "cluster",
        title: rangeLabel(mission.id, slice),
        subtitle: `${slice.length} capabilities`,
        feature: null,
        stateCounts: emptyStateCounts(),
        truthCounts: emptySingleTruthCounts(),
        totalFeatures: 0,
        totalFiles: 0,
        descendantCount: 0,
        children: [],
        parentId,
        depth: 0,
      };
      nodes[parentId].children.push(subId);
      for (const f of slice) {
        nodes[subId].children.push(f.id);
        nodes[f.id].parentId = subId;
      }
    }
  };

  let effectiveGrouping: FeatureMindMapTree["effectiveGrouping"] = hasExplicitHierarchy
    ? "explicit"
    : "flat";

  const shouldClusterRoots =
    groupingMode !== "auto" ||
    (!hasExplicitHierarchy && rootFeatures.length > maxDirectChildren) ||
    (hasExplicitHierarchy && rootFeatures.length > maxDirectChildren * 2);

  if (!shouldClusterRoots) {
    for (const feature of rootFeatures) {
      nodes[rootId].children.push(feature.id);
      nodes[feature.id].parentId = rootId;
    }
  } else {
    const useTopic = groupingMode === "topic" || groupingMode === "auto";
    let groupedByTopic: Array<{ key: string; label: string; items: Feature[] }> | null = null;

    if (useTopic) {
      const buckets = new Map<string, { label: string; items: Feature[] }>();
      let matchedCount = 0;
      for (const feature of rootFeatures) {
        const topic = extractTopic(feature);
        if (topic) {
          matchedCount += 1;
          const bucket = buckets.get(topic.key) ?? { label: topic.label, items: [] };
          bucket.items.push(feature);
          buckets.set(topic.key, bucket);
        } else {
          const bucket = buckets.get("other") ?? { label: "General Capabilities", items: [] };
          bucket.items.push(feature);
          buckets.set("other", bucket);
        }
      }

      // Collapse singleton topic buckets into General Capabilities when dense
      // so we don't produce 40 1-item branches.
      const meaningful: Array<{ key: string; label: string; items: Feature[] }> = [];
      const overflow: Feature[] = [];
      for (const [key, bucket] of buckets.entries()) {
        if (key === "other") {
          overflow.push(...bucket.items);
        } else if (bucket.items.length >= 2) {
          meaningful.push({ key, label: bucket.label, items: bucket.items });
        } else {
          overflow.push(...bucket.items);
        }
      }
      meaningful.sort(
        (a, b) => b.items.length - a.items.length || a.label.localeCompare(b.label),
      );

      const meaningfulCoverage =
        rootFeatures.length === 0
          ? 0
          : meaningful.reduce((sum, g) => sum + g.items.length, 0) / rootFeatures.length;

      if (
        groupingMode === "topic" ||
        (meaningful.length >= 2 && matchedCount > 0 && meaningfulCoverage >= 0.4)
      ) {
        if (overflow.length > 0) {
          meaningful.push({
            key: "general",
            label: "General Capabilities",
            items: overflow,
          });
        }
        groupedByTopic = meaningful;
      }
    }

    if (groupedByTopic && groupedByTopic.length > 0) {
      effectiveGrouping = "topic";
      for (const group of groupedByTopic) {
        const clusterId = `cluster:${mission.id}:${group.key}`;
        nodes[clusterId] = {
          id: clusterId,
          nodeKind: "cluster",
          title: group.label,
          subtitle: `${group.items.length} capabilities`,
          feature: null,
          stateCounts: emptyStateCounts(),
          truthCounts: emptySingleTruthCounts(),
          totalFeatures: 0,
          totalFiles: 0,
          descendantCount: 0,
          children: [],
          parentId: rootId,
          depth: 1,
        };
        nodes[rootId].children.push(clusterId);
        attachWithRangeFolding(clusterId, group.items, clusterId);
      }
    } else {
      effectiveGrouping = "state";
      for (const state of STATES) {
        const items = rootFeatures.filter((f) => f.state === state);
        if (items.length === 0) continue;
        const clusterId = `cluster:${mission.id}:state-${state}`;
        nodes[clusterId] = {
          id: clusterId,
          nodeKind: "cluster",
          title: STATE_INFO[state].label,
          subtitle: `${items.length} capabilities`,
          feature: null,
          stateCounts: emptyStateCounts(),
          truthCounts: emptySingleTruthCounts(),
          totalFeatures: 0,
          totalFiles: 0,
          descendantCount: 0,
          children: [],
          parentId: rootId,
          depth: 1,
          clusterState: state,
        };
        nodes[rootId].children.push(clusterId);
        attachWithRangeFolding(clusterId, items, clusterId);
      }
    }
  }

  // Compute depths, stateCounts, truthCounts, totalFeatures, totalFiles, and descendantCount bottom-up.
  function populateMetrics(nodeId: string, depth: number): Set<string> {
    const node = nodes[nodeId];
    node.depth = depth;
    const counts = emptyStateCounts();
    const truthCounts = emptySingleTruthCounts();
    const files = new Set<string>();
    let totalFeatures = 0;
    let descendantCount = 0;

    if (node.feature) {
      counts[node.feature.state] += 1;
      truthCounts[node.feature.single_truth.kind] += 1;
      totalFeatures += 1;
      for (const file of node.feature.files) {
        if (file) files.add(file);
      }
    }

    for (const childId of node.children) {
      const childFiles = populateMetrics(childId, depth + 1);
      const child = nodes[childId];
      for (const state of STATES) {
        counts[state] += child.stateCounts[state];
      }
      for (const kind of FEATURE_TRUTH_KINDS) {
        truthCounts[kind] += child.truthCounts[kind];
      }
      for (const file of childFiles) {
        files.add(file);
      }
      totalFeatures += child.totalFeatures;
      descendantCount += 1 + child.descendantCount;
    }

    node.stateCounts = counts;
    node.truthCounts = truthCounts;
    node.totalFeatures = totalFeatures;
    node.totalFiles = files.size;
    node.descendantCount = descendantCount;
    return files;
  }

  populateMetrics(rootId, 0);

  return {
    rootId,
    nodes,
    featureIds: mission.features.map((f) => f.id),
    hasExplicitHierarchy,
    effectiveGrouping,
  };
}

/** Choose a clean initial expanded set so small maps open fully and dense maps
 * (like 189 objectives) open to their top-level branches without overlap. */
export function defaultExpandedIds(tree: FeatureMindMapTree): Set<string> {
  const expanded = new Set<string>([tree.rootId]);
  const root = tree.nodes[tree.rootId];
  if (!root) return expanded;

  const totalNodes = Object.keys(tree.nodes).length;
  if (totalNodes <= 30) {
    for (const node of Object.values(tree.nodes)) {
      if (node.children.length > 0) {
        expanded.add(node.id);
      }
    }
    return expanded;
  }

  // For dense missions (> 48 features), keep only the root expanded so the
  // user lands on clean top-level domain/state branches with +N counts.
  if (root.totalFeatures > 48) {
    return expanded;
  }

  // For medium trees, expand depth 1 only if the resulting visible count stays calm.
  const depth1Children = root.children.reduce(
    (sum, childId) => sum + (tree.nodes[childId]?.children.length ?? 0),
    0,
  );
  if (depth1Children <= 20) {
    for (const childId of root.children) {
      if ((tree.nodes[childId]?.children.length ?? 0) > 0) {
        expanded.add(childId);
      }
    }
  }
  return expanded;
}

/** Expand every branch node in the tree. */
export function allBranchIds(tree: FeatureMindMapTree): Set<string> {
  const ids = new Set<string>();
  for (const node of Object.values(tree.nodes)) {
    if (node.children.length > 0) {
      ids.add(node.id);
    }
  }
  return ids;
}

/** Return ancestor node IDs (from root down to immediate parent) for a node. */
export function ancestorsOf(tree: FeatureMindMapTree, nodeId: string): string[] {
  const result: string[] = [];
  const seen = new Set<string>();
  let cur = tree.nodes[nodeId]?.parentId ?? null;
  while (cur !== null && !seen.has(cur)) {
    seen.add(cur);
    result.push(cur);
    cur = tree.nodes[cur]?.parentId ?? null;
  }
  return result.reverse();
}

/** Search nodes across id, title, summary, tags, files, objectives, and sources. */
export function searchMindMap(
  tree: FeatureMindMapTree,
  rawQuery: string,
): { matchedIds: Set<string>; ancestorIds: Set<string> } {
  const query = rawQuery.trim().toLowerCase();
  const matchedIds = new Set<string>();
  const ancestorIds = new Set<string>();
  if (!query) return { matchedIds, ancestorIds };

  for (const node of Object.values(tree.nodes)) {
    if (node.nodeKind === "mission") continue;
    let matches =
      node.title.toLowerCase().includes(query) ||
      node.id.toLowerCase().includes(query);

    if (!matches && node.feature) {
      const f = node.feature;
      matches =
        (f.title_zh?.toLowerCase().includes(query) ?? false) ||
        (f.summary?.toLowerCase().includes(query) ?? false) ||
        (f.summary_zh?.toLowerCase().includes(query) ?? false) ||
        f.kind.toLowerCase().includes(query) ||
        f.state.toLowerCase().includes(query) ||
        f.tags.some((t) => t.toLowerCase().includes(query)) ||
        f.files.some((file) => file.toLowerCase().includes(query)) ||
        f.objectives.some(
          (obj) => String(obj) === query || String(obj).padStart(3, "0").includes(query),
        ) ||
        f.sources.some(
          (src) =>
            src.ref.toLowerCase().includes(query) ||
            (src.title?.toLowerCase().includes(query) ?? false),
        );
    }

    if (matches) {
      matchedIds.add(node.id);
      for (const ancestorId of ancestorsOf(tree, node.id)) {
        ancestorIds.add(ancestorId);
      }
    }
  }

  return { matchedIds, ancestorIds };
}

/** True when `rel` is a `contains` relation between a parent and direct child
 * already connected by the mind-map hierarchy trunk. */
export function isHierarchyRedundantRelation(
  tree: FeatureMindMapTree,
  sourceId: string,
  rel: { kind: RelationKind; target: string },
): boolean {
  return rel.kind === "contains" && tree.nodes[rel.target]?.parentId === sourceId;
}

/** Count non-hierarchy-redundant outgoing and incoming links for a feature. */
export function summarizeFeatureLinks(
  featureId: string,
  tree: FeatureMindMapTree,
  relationIndex: RelationIndex,
): { outgoing: number; incoming: number; total: number } {
  let outgoing = 0;
  for (const rel of relationIndex.outgoing[featureId] ?? []) {
    if (!isHierarchyRedundantRelation(tree, featureId, rel)) {
      outgoing += 1;
    }
  }
  let incoming = 0;
  for (const rel of relationIndex.incoming[featureId] ?? []) {
    if (!isHierarchyRedundantRelation(tree, rel.source, { kind: rel.kind, target: featureId })) {
      incoming += 1;
    }
  }
  return { outgoing, incoming, total: outgoing + incoming };
}

function estimatePillWidth(edge: MindMapRelationEdge): number {
  const kindLen = Math.max(edge.kind.length, 4);
  const chars =
    edge.bundleCount && edge.bundleCount > 1
      ? Math.min(30, kindLen + String(edge.bundleCount).length + 3)
      : edge.label && edge.label.trim() !== ""
        ? Math.min(30, kindLen + edge.label.trim().length + 2)
        : kindLen;
  return Math.min(220, chars * 6.8 + 20);
}

/** Select which focused relation arcs should display inline pill labels so
 * high-degree hub nodes remain readable without stacked pill collisions. */
export function selectVisibleRelationLabels(
  edges: readonly MindMapRelationEdge[],
  activeFocusId: string | null,
  options: { maxLabels?: number; minVerticalGap?: number } = {},
): Set<string> {
  const visible = new Set<string>();
  if (activeFocusId === null) return visible;

  const minVerticalGap = options.minVerticalGap ?? 24;
  const connected = edges.filter(
    (edge) => edge.sourceId === activeFocusId || edge.targetId === activeFocusId,
  );
  if (connected.length === 0) return visible;

  const hasBundled = connected.some((edge) => (edge.bundleCount ?? 1) > 1);
  const maxLabels = options.maxLabels ?? (hasBundled ? 8 : 4);
  const isHub = !hasBundled && connected.length > 6;
  const candidates = isHub
    ? connected.filter(
        (edge) =>
          (edge.label !== null && edge.label.trim() !== "") || edge.kind === "blocks",
      )
    : connected;

  const ordered = [...candidates].sort((a, b) => {
    const aHasLabel = a.label !== null && a.label.trim() !== "" ? 0 : 1;
    const bHasLabel = b.label !== null && b.label.trim() !== "" ? 0 : 1;
    if (aHasLabel !== bHasLabel) return aHasLabel - bHasLabel;
    const aBlocks = a.kind === "blocks" ? 0 : 1;
    const bBlocks = b.kind === "blocks" ? 0 : 1;
    if (aBlocks !== bBlocks) return aBlocks - bBlocks;
    const aBundle = a.bundleCount ?? 1;
    const bBundle = b.bundleCount ?? 1;
    if (aBundle !== bBundle) return bBundle - aBundle;
    if (a.labelY !== b.labelY) return a.labelY - b.labelY;
    if (a.labelX !== b.labelX) return a.labelX - b.labelX;
    return a.id.localeCompare(b.id);
  });

  const placed: Array<{ x: number; y: number; width: number }> = [];
  const cap = isHub || hasBundled ? maxLabels : ordered.length;
  for (const edge of ordered) {
    if (visible.size >= cap) break;
    const width = estimatePillWidth(edge);
    const collides = placed.some(
      (pt) =>
        Math.abs(edge.labelY - pt.y) < minVerticalGap &&
        Math.abs(edge.labelX - pt.x) < (width + pt.width) / 2 + 8,
    );
    if (collides) continue;
    visible.add(edge.id);
    placed.push({ x: edge.labelX, y: edge.labelY, width });
  }
  return visible;
}
