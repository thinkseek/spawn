import {
  FEATURE_TRUTH_KINDS,
  STATES,
  STATE_INFO,
  emptySingleTruthCounts,
  type Feature,
  type FeatureMission,
  type FeatureState,
  type RelationKind,
} from "../features.ts";
import {
  emptyStateCounts,
  extractTopic,
  firstLine,
  rangeLabel,
  sortFeaturesDeterministically,
} from "./edges.ts";
import type {
  BuildTreeOptions,
  FeatureMindMapTree,
  MindMapNodeKind,
  MindMapRelationEdge,
  MindMapTreeNode,
  RelationIndex,
} from "./types.ts";

function makeNode(
  id: string,
  nodeKind: MindMapNodeKind,
  title: string,
  subtitle: string,
  parentId: string | null,
  depth: number,
  feature: Feature | null = null,
  clusterState?: FeatureState,
): MindMapTreeNode {
  return {
    id,
    nodeKind,
    title,
    subtitle,
    feature,
    stateCounts: emptyStateCounts(),
    truthCounts: emptySingleTruthCounts(),
    totalFeatures: feature ? 1 : 0,
    totalFiles: feature ? feature.files.length : 0,
    descendantCount: 0,
    children: [],
    parentId,
    depth,
    ...(clusterState ? { clusterState } : {}),
  };
}

export function buildFeatureMindMapTree(
  mission: FeatureMission,
  options: BuildTreeOptions = {},
): FeatureMindMapTree {
  const maxDirect = Math.max(4, options.maxDirectChildren ?? 12);
  const groupingMode = options.groupingMode ?? "auto";
  const rootId = `mission:${mission.id}`;
  const nodes: Record<string, MindMapTreeNode> = {
    [rootId]: makeNode(
      rootId,
      "mission",
      firstLine(mission.text) || `Mission #${mission.id}`,
      `mission #${mission.id} · ${mission.features.length} capabilities`,
      null,
      0,
    ),
  };

  const byId = new Map(mission.features.map((f) => [f.id, f]));
  const validParent = new Map<string, string>();
  for (const f of mission.features) {
    if (f.parent && f.parent !== f.id && byId.has(f.parent)) validParent.set(f.id, f.parent);
  }
  for (const id of [...validParent.keys()].sort()) {
    const seen = new Set([id]);
    for (let cur = validParent.get(id); cur !== undefined; cur = validParent.get(cur)) {
      if (seen.has(cur)) {
        validParent.delete(id);
        break;
      }
      seen.add(cur);
    }
  }
  const hasExplicitHierarchy = validParent.size > 0;
  for (const f of mission.features)
    nodes[f.id] = makeNode(f.id, "feature", f.title, f.id, null, 1, f);

  const rootFeatures: Feature[] = [];
  for (const f of sortFeaturesDeterministically(mission.features)) {
    const pid = validParent.get(f.id);
    if (pid) {
      nodes[pid].children.push(f.id);
      nodes[f.id].parentId = pid;
    } else {
      rootFeatures.push(f);
    }
  }

  const attachFolded = (parentId: string, features: Feature[], prefix: string) => {
    const ordered = sortFeaturesDeterministically(features);
    if (ordered.length <= maxDirect) {
      for (const f of ordered) {
        nodes[parentId].children.push(f.id);
        nodes[f.id].parentId = parentId;
      }
      return;
    }
    const chunks = Math.ceil(ordered.length / maxDirect);
    for (let i = 0; i < chunks; i += 1) {
      const slice = ordered.slice(i * maxDirect, (i + 1) * maxDirect);
      const subId = `${prefix}:range-${i + 1}`;
      nodes[subId] = makeNode(
        subId,
        "cluster",
        rangeLabel(mission.id, slice),
        `${slice.length} capabilities`,
        parentId,
        0,
      );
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
  const shouldCluster =
    groupingMode !== "auto" ||
    (!hasExplicitHierarchy && rootFeatures.length > maxDirect) ||
    (hasExplicitHierarchy && rootFeatures.length > maxDirect * 2);

  if (!shouldCluster) {
    for (const f of rootFeatures) {
      nodes[rootId].children.push(f.id);
      nodes[f.id].parentId = rootId;
    }
  } else {
    let groupedByTopic: Array<{ key: string; label: string; items: Feature[] }> | null = null;
    if (groupingMode === "topic" || groupingMode === "auto") {
      const buckets = new Map<string, { label: string; items: Feature[] }>();
      let matched = 0;
      for (const f of rootFeatures) {
        const t = extractTopic(f);
        const key = t ? t.key : "other";
        if (t) matched += 1;
        const b = buckets.get(key) ?? { label: t ? t.label : "General Capabilities", items: [] };
        b.items.push(f);
        buckets.set(key, b);
      }
      const meaningful: Array<{ key: string; label: string; items: Feature[] }> = [];
      const overflow: Feature[] = [];
      for (const [key, b] of buckets) {
        if (key !== "other" && b.items.length >= 2)
          meaningful.push({ key, label: b.label, items: b.items });
        else overflow.push(...b.items);
      }
      meaningful.sort((a, b) => b.items.length - a.items.length || a.label.localeCompare(b.label));
      const coverage = rootFeatures.length
        ? meaningful.reduce((s, g) => s + g.items.length, 0) / rootFeatures.length
        : 0;
      if (groupingMode === "topic" || (meaningful.length >= 2 && matched > 0 && coverage >= 0.4)) {
        if (overflow.length)
          meaningful.push({ key: "general", label: "General Capabilities", items: overflow });
        groupedByTopic = meaningful;
      }
    }
    if (groupedByTopic?.length) {
      effectiveGrouping = "topic";
      for (const g of groupedByTopic) {
        const cid = `cluster:${mission.id}:${g.key}`;
        nodes[cid] = makeNode(cid, "cluster", g.label, `${g.items.length} capabilities`, rootId, 1);
        nodes[rootId].children.push(cid);
        attachFolded(cid, g.items, cid);
      }
    } else {
      effectiveGrouping = "state";
      for (const state of STATES) {
        const items = rootFeatures.filter((f) => f.state === state);
        if (!items.length) continue;
        const cid = `cluster:${mission.id}:state-${state}`;
        nodes[cid] = makeNode(
          cid,
          "cluster",
          STATE_INFO[state].label,
          `${items.length} capabilities`,
          rootId,
          1,
          null,
          state,
        );
        nodes[rootId].children.push(cid);
        attachFolded(cid, items, cid);
      }
    }
  }

  function populate(nodeId: string, depth: number): Set<string> {
    const n = nodes[nodeId];
    n.depth = depth;
    const stateCounts = emptyStateCounts();
    const truthCounts = emptySingleTruthCounts();
    const files = new Set<string>();
    let totalFeatures = 0;
    let descendantCount = 0;
    if (n.feature) {
      stateCounts[n.feature.state] += 1;
      truthCounts[n.feature.single_truth.kind] += 1;
      totalFeatures += 1;
      for (const file of n.feature.files) if (file) files.add(file);
    }
    for (const cid of n.children) {
      for (const file of populate(cid, depth + 1)) files.add(file);
      const child = nodes[cid];
      for (const s of STATES) stateCounts[s] += child.stateCounts[s];
      for (const k of FEATURE_TRUTH_KINDS) truthCounts[k] += child.truthCounts[k];
      totalFeatures += child.totalFeatures;
      descendantCount += 1 + child.descendantCount;
    }
    n.stateCounts = stateCounts;
    n.truthCounts = truthCounts;
    n.totalFeatures = totalFeatures;
    n.totalFiles = files.size;
    n.descendantCount = descendantCount;
    return files;
  }
  populate(rootId, 0);

  return {
    rootId,
    nodes,
    featureIds: mission.features.map((f) => f.id),
    hasExplicitHierarchy,
    effectiveGrouping,
  };
}

export function defaultExpandedIds(tree: FeatureMindMapTree): Set<string> {
  const expanded = new Set([tree.rootId]);
  const root = tree.nodes[tree.rootId];
  if (!root) return expanded;
  if (Object.keys(tree.nodes).length <= 30) {
    for (const n of Object.values(tree.nodes)) if (n.children.length > 0) expanded.add(n.id);
    return expanded;
  }
  if (root.totalFeatures > 48) return expanded;
  const depth1 = root.children.reduce((s, cid) => s + (tree.nodes[cid]?.children.length ?? 0), 0);
  if (depth1 <= 20) {
    for (const cid of root.children)
      if ((tree.nodes[cid]?.children.length ?? 0) > 0) expanded.add(cid);
  }
  return expanded;
}

export const allBranchIds = (tree: FeatureMindMapTree): Set<string> =>
  new Set(
    Object.values(tree.nodes)
      .filter((n) => n.children.length > 0)
      .map((n) => n.id),
  );

export function ancestorsOf(tree: FeatureMindMapTree, nodeId: string): string[] {
  const out: string[] = [];
  const seen = new Set<string>();
  for (
    let cur = tree.nodes[nodeId]?.parentId ?? null;
    cur && !seen.has(cur);
    cur = tree.nodes[cur]?.parentId ?? null
  ) {
    seen.add(cur);
    out.push(cur);
  }
  return out.reverse();
}

export function searchMindMap(tree: FeatureMindMapTree, rawQuery: string) {
  const q = rawQuery.trim().toLowerCase();
  const matchedIds = new Set<string>();
  const ancestorIds = new Set<string>();
  if (!q) return { matchedIds, ancestorIds };
  for (const n of Object.values(tree.nodes)) {
    if (n.nodeKind === "mission") continue;
    const f = n.feature;
    const hit =
      n.title.toLowerCase().includes(q) ||
      n.id.toLowerCase().includes(q) ||
      (f !== null &&
        [
          f.title_zh,
          f.summary,
          f.summary_zh,
          f.kind,
          f.state,
          ...f.tags,
          ...f.files,
          ...f.objectives.flatMap((o) => [String(o), String(o).padStart(3, "0")]),
          ...f.sources.flatMap((s) => [s.ref, s.title]),
        ].some((s) => s?.toLowerCase().includes(q)));
    if (hit) {
      matchedIds.add(n.id);
      for (const a of ancestorsOf(tree, n.id)) ancestorIds.add(a);
    }
  }
  return { matchedIds, ancestorIds };
}

export const isHierarchyRedundantRelation = (
  tree: FeatureMindMapTree,
  sourceId: string,
  rel: { kind: RelationKind; target: string },
): boolean => rel.kind === "contains" && tree.nodes[rel.target]?.parentId === sourceId;

export function summarizeFeatureLinks(
  featureId: string,
  tree: FeatureMindMapTree,
  relIdx: RelationIndex,
) {
  const outgoing = (relIdx.outgoing[featureId] ?? []).filter(
    (r) => !isHierarchyRedundantRelation(tree, featureId, r),
  ).length;
  const incoming = (relIdx.incoming[featureId] ?? []).filter(
    (r) => !isHierarchyRedundantRelation(tree, r.source, { kind: r.kind, target: featureId }),
  ).length;
  return { outgoing, incoming, total: outgoing + incoming };
}

function estimatePillWidth(edge: MindMapRelationEdge): number {
  const k = Math.max(edge.kind.length, 4);
  const chars =
    edge.bundleCount && edge.bundleCount > 1
      ? Math.min(30, k + String(edge.bundleCount).length + 3)
      : edge.label?.trim()
        ? Math.min(30, k + edge.label.trim().length + 2)
        : k;
  return Math.min(220, chars * 6.8 + 20);
}

export function selectVisibleRelationLabels(
  edges: readonly MindMapRelationEdge[],
  activeFocusId: string | null,
  options: { maxLabels?: number; minVerticalGap?: number } = {},
): Set<string> {
  const visible = new Set<string>();
  if (activeFocusId === null) return visible;
  const minGap = options.minVerticalGap ?? 24;
  const connected = edges.filter(
    (e) => e.sourceId === activeFocusId || e.targetId === activeFocusId,
  );
  if (!connected.length) return visible;

  const hasBundled = connected.some((e) => (e.bundleCount ?? 1) > 1);
  const maxLabels = options.maxLabels ?? (hasBundled ? 8 : 4);
  const isHub = !hasBundled && connected.length > 6;
  const candidates = isHub
    ? connected.filter((e) => Boolean(e.label?.trim()) || e.kind === "blocks")
    : connected;
  const ordered = [...candidates].sort(
    (a, b) =>
      (a.label?.trim() ? 0 : 1) - (b.label?.trim() ? 0 : 1) ||
      (a.kind === "blocks" ? 0 : 1) - (b.kind === "blocks" ? 0 : 1) ||
      (b.bundleCount ?? 1) - (a.bundleCount ?? 1) ||
      a.labelY - b.labelY ||
      a.labelX - b.labelX ||
      a.id.localeCompare(b.id),
  );

  const placed: Array<{ x: number; y: number; width: number }> = [];
  const cap = isHub || hasBundled ? maxLabels : ordered.length;
  for (const e of ordered) {
    if (visible.size >= cap) break;
    const width = estimatePillWidth(e);
    if (
      placed.some(
        (p) =>
          Math.abs(e.labelY - p.y) < minGap && Math.abs(e.labelX - p.x) < (width + p.width) / 2 + 8,
      )
    )
      continue;
    visible.add(e.id);
    placed.push({ x: e.labelX, y: e.labelY, width });
  }
  return visible;
}
