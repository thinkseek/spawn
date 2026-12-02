// Pure TypeScript mind-map tree, typed-relation graph, bidirectional file
// index, validation, search, and deterministic left-to-right layout engine.
//
// Zero React or DOM imports so every function is 100% testable under
// `node --test`. Never derives or mutates feature states: every state comes
// straight from the server's Feature read model.

import type {
  Feature,
  FeatureLocale,
  FeatureMission,
  FeatureState,
  RelationKind,
} from "./features.ts";
import { RELATION_KINDS, STATE_INFO, STATES } from "./features.ts";

export interface RelationMeta {
  label: string;
  inverseLabel: string;
  /** CSS custom property used for SVG stroke & arrowhead fill. */
  strokeVar: string;
  /** Tailwind badge styling using Spawn design tokens. */
  badgeClass: string;
  /** Optional SVG stroke-dasharray pattern for visual distinction. */
  dashArray?: string;
}

export const RELATION_META: Record<RelationKind, RelationMeta> = {
  depends_on: {
    label: "depends on",
    inverseLabel: "required by",
    strokeVar: "var(--info)",
    badgeClass: "bg-info-tint text-info",
  },
  blocks: {
    label: "blocks",
    inverseLabel: "blocked by",
    strokeVar: "var(--destructive)",
    badgeClass: "bg-fail-tint text-destructive",
  },
  implements: {
    label: "implements",
    inverseLabel: "implemented by",
    strokeVar: "var(--success)",
    badgeClass: "bg-ok-tint text-success",
  },
  extends: {
    label: "extends",
    inverseLabel: "extended by",
    strokeVar: "var(--trace-tool)",
    badgeClass: "bg-ok-tint text-success",
    dashArray: "5 3",
  },
  relates_to: {
    label: "relates to",
    inverseLabel: "related to",
    strokeVar: "var(--muted-foreground)",
    badgeClass: "bg-idle-tint text-muted-foreground",
    dashArray: "2 3",
  },
  supersedes: {
    label: "supersedes",
    inverseLabel: "superseded by",
    strokeVar: "var(--warning)",
    badgeClass: "bg-wait-tint text-warning",
    dashArray: "6 3",
  },
  verifies: {
    label: "verifies",
    inverseLabel: "verified by",
    strokeVar: "var(--ok-mark)",
    badgeClass: "bg-ok-tint text-success",
    dashArray: "6 2 2 2",
  },
  documented_by: {
    label: "documented by",
    inverseLabel: "documents",
    strokeVar: "var(--jev)",
    badgeClass: "bg-judge-tint text-jev",
    dashArray: "3 3",
  },
  contains: {
    label: "contains",
    inverseLabel: "contained by",
    strokeVar: "var(--accent-ink)",
    badgeClass: "bg-info-tint text-accent-ink",
  },
};

export type GraphGroupingMode = "auto" | "topic" | "state";

export type MindMapNodeKind = "mission" | "cluster" | "feature";

export interface MindMapTreeNode {
  id: string;
  nodeKind: MindMapNodeKind;
  title: string;
  subtitle: string | null;
  feature: Feature | null;
  /** Feature state distribution across this node's subtree (including self if feature). */
  stateCounts: Record<FeatureState, number>;
  /** Total feature nodes contained in this subtree (including self if feature). */
  totalFeatures: number;
  /** Unique repository files across this node and its descendants. */
  totalFiles: number;
  /** Number of descendant tree nodes (direct + transitive children). */
  descendantCount: number;
  /** Direct child IDs in deterministic display order. */
  children: string[];
  parentId: string | null;
  depth: number;
  clusterState?: FeatureState | null;
}

export interface FeatureMindMapTree {
  rootId: string;
  nodes: Record<string, MindMapTreeNode>;
  /** Feature id -> tree node id (identical for feature nodes). */
  featureIds: string[];
  /** Whether explicit `parent` hierarchy links shaped the tree. */
  hasExplicitHierarchy: boolean;
  /** Effective grouping used when organizing flat roots. */
  effectiveGrouping: "explicit" | "flat" | "topic" | "state";
}

export interface FileIndex {
  /** Repo-relative file path -> sorted owning features. */
  fileToFeatures: Record<string, Feature[]>;
  /** Only files owned by > 1 feature (many-to-many shared files). */
  sharedFiles: Record<string, Feature[]>;
  /** Sorted unique file paths across the mission. */
  allFiles: string[];
}

export interface OutgoingRelation {
  kind: RelationKind;
  target: string;
  label: string | null;
  targetFeature: Feature | null;
}

export interface IncomingRelation {
  kind: RelationKind;
  source: string;
  label: string | null;
  sourceFeature: Feature | null;
}

export interface RelationIndex {
  outgoing: Record<string, OutgoingRelation[]>;
  incoming: Record<string, IncomingRelation[]>;
  /** Counts per relation kind across the mission. */
  countsByKind: Record<RelationKind, number>;
  total: number;
}

export type ValidationIssueKind =
  | "self_link"
  | "dangling_parent"
  | "dangling_relation"
  | "parent_cycle"
  | "depends_on_cycle"
  | "contains_cycle";

export interface GraphValidationIssue {
  kind: ValidationIssueKind;
  featureId: string;
  targetId?: string;
  relationKind?: RelationKind;
  cycle?: string[];
  message: string;
}

export interface PositionedMindMapNode {
  id: string;
  node: MindMapTreeNode;
  x: number;
  y: number;
  width: number;
  height: number;
  expanded: boolean;
  hasChildren: boolean;
  /** Count of hidden descendant nodes when collapsed (0 when expanded or leaf). */
  collapsedCount: number;
  isMatch: boolean;
  isDimmed: boolean;
}

export interface MindMapHierarchyEdge {
  id: string;
  sourceId: string;
  targetId: string;
  path: string;
}

export interface MindMapRelationEdge {
  id: string;
  sourceId: string;
  targetId: string;
  kind: RelationKind;
  label: string | null;
  /** Number of individual edges aggregated into this bundled arc (> 1 when bundled). */
  bundleCount?: number;
  path: string;
  labelX: number;
  labelY: number;
}

export interface MindMapLayout {
  nodes: PositionedMindMapNode[];
  nodeMap: Record<string, PositionedMindMapNode>;
  hierarchyEdges: MindMapHierarchyEdge[];
  relationEdges: MindMapRelationEdge[];
  /** Number of relations whose endpoints are currently collapsed/hidden. */
  hiddenRelationCount: number;
  width: number;
  height: number;
  matchedIds: Set<string>;
  totalVisibleFeatures: number;
}

export interface BuildTreeOptions {
  groupingMode?: GraphGroupingMode;
  /** Max direct feature leaves in a flat cluster before splitting into range sub-branches. */
  maxDirectChildren?: number;
}

export interface LayoutOptions {
  expandedIds: Set<string>;
  searchQuery?: string;
  activeRelationKinds?: Set<RelationKind>;
  relationIndex?: RelationIndex;
}

const NODE_DIMENSIONS: Record<MindMapNodeKind, { width: number; height: number }> = {
  mission: { width: 268, height: 100 },
  cluster: { width: 252, height: 88 },
  feature: { width: 272, height: 108 },
};

const COL_GAP = 92;
const LEAF_COL_GAP = 64;
const ROW_GAP = 16;
const PADDING = 48;

function emptyStateCounts(): Record<FeatureState, number> {
  return { planned: 0, implemented: 0, verified: 0, live: 0 };
}

function firstLine(text: string): string {
  const line = text.split(/\r?\n/, 1)[0]?.trim() ?? "";
  return line.length > 96 ? `${line.slice(0, 95)}…` : line;
}

/** Build a bidirectional index of repo files -> owning features. */
export function buildFileIndex(features: Feature[]): FileIndex {
  const fileToFeatures: Record<string, Feature[]> = {};
  const sortedFeatures = [...features].sort((a, b) => a.id.localeCompare(b.id));
  for (const feature of sortedFeatures) {
    const seenForFeature = new Set<string>();
    for (const file of feature.files) {
      if (!file || seenForFeature.has(file)) continue;
      seenForFeature.add(file);
      if (!fileToFeatures[file]) {
        fileToFeatures[file] = [];
      }
      fileToFeatures[file].push(feature);
    }
  }
  const allFiles = Object.keys(fileToFeatures).sort((a, b) => a.localeCompare(b));
  const sharedFiles: Record<string, Feature[]> = {};
  for (const file of allFiles) {
    if (fileToFeatures[file].length > 1) {
      sharedFiles[file] = fileToFeatures[file];
    }
  }
  return { fileToFeatures, sharedFiles, allFiles };
}

/** Co-owning features of a file, excluding the currently inspected feature. */
export function getSharedCoOwners(
  index: FileIndex,
  filePath: string,
  excludeFeatureId: string,
): Feature[] {
  const owners = index.fileToFeatures[filePath];
  if (!owners || owners.length <= 1) return [];
  return owners.filter((owner) => owner.id !== excludeFeatureId);
}

/** Build outgoing & incoming typed-relation lookup maps. */
export function buildRelationIndex(features: Feature[]): RelationIndex {
  const byId = new Map<string, Feature>(features.map((f) => [f.id, f]));
  const outgoing: Record<string, OutgoingRelation[]> = {};
  const incoming: Record<string, IncomingRelation[]> = {};
  const countsByKind = Object.fromEntries(
    RELATION_KINDS.map((kind) => [kind, 0]),
  ) as Record<RelationKind, number>;

  let total = 0;
  for (const feature of features) {
    outgoing[feature.id] = [];
    if (!incoming[feature.id]) incoming[feature.id] = [];
  }

  for (const feature of features) {
    for (const rel of feature.relations) {
      const targetFeature = byId.get(rel.target) ?? null;
      outgoing[feature.id].push({
        kind: rel.kind,
        target: rel.target,
        label: rel.label,
        targetFeature,
      });
      if (!incoming[rel.target]) incoming[rel.target] = [];
      incoming[rel.target].push({
        kind: rel.kind,
        source: feature.id,
        label: rel.label,
        sourceFeature: feature,
      });
      countsByKind[rel.kind] += 1;
      total += 1;
    }
  }

  return { outgoing, incoming, countsByKind, total };
}

/** Validate explicit feature links and hierarchy, detecting self-links,
 * dangling targets, and cycles in `parent`, `depends_on`, and `contains`. */
export function validateFeatureGraph(features: Feature[]): GraphValidationIssue[] {
  const issues: GraphValidationIssue[] = [];
  const ids = new Set(features.map((f) => f.id));

  const parentEdges = new Map<string, string[]>();
  const dependsEdges = new Map<string, string[]>();
  const containsEdges = new Map<string, string[]>();

  for (const feature of features) {
    if (feature.parent !== null) {
      if (feature.parent === feature.id) {
        issues.push({
          kind: "self_link",
          featureId: feature.id,
          targetId: feature.parent,
          message: `Feature \`${feature.id}\` cannot be its own parent`,
        });
      } else if (!ids.has(feature.parent)) {
        issues.push({
          kind: "dangling_parent",
          featureId: feature.id,
          targetId: feature.parent,
          message: `Feature \`${feature.id}\` references missing parent \`${feature.parent}\``,
        });
      } else {
        parentEdges.set(feature.id, [feature.parent]);
      }
    }

    for (const rel of feature.relations) {
      if (rel.target === feature.id) {
        issues.push({
          kind: "self_link",
          featureId: feature.id,
          targetId: rel.target,
          relationKind: rel.kind,
          message: `Feature \`${feature.id}\` cannot link \`${rel.kind}\` to itself`,
        });
      } else if (!ids.has(rel.target)) {
        issues.push({
          kind: "dangling_relation",
          featureId: feature.id,
          targetId: rel.target,
          relationKind: rel.kind,
          message: `Feature \`${feature.id}\` relation \`${rel.kind}\` references missing target \`${rel.target}\``,
        });
      } else if (rel.kind === "depends_on") {
        const list = dependsEdges.get(feature.id) ?? [];
        list.push(rel.target);
        dependsEdges.set(feature.id, list);
      } else if (rel.kind === "contains") {
        const list = containsEdges.get(feature.id) ?? [];
        list.push(rel.target);
        containsEdges.set(feature.id, list);
      }
    }
  }

  for (const cycle of findCycles(parentEdges)) {
    issues.push({
      kind: "parent_cycle",
      featureId: cycle[0],
      cycle,
      message: `Parent hierarchy cycle: ${cycle.join(" -> ")}`,
    });
  }
  for (const cycle of findCycles(dependsEdges)) {
    issues.push({
      kind: "depends_on_cycle",
      featureId: cycle[0],
      cycle,
      message: `depends_on cycle: ${cycle.join(" -> ")}`,
    });
  }
  for (const cycle of findCycles(containsEdges)) {
    issues.push({
      kind: "contains_cycle",
      featureId: cycle[0],
      cycle,
      message: `contains cycle: ${cycle.join(" -> ")}`,
    });
  }

  return issues;
}

function findCycles(edges: Map<string, string[]>): string[][] {
  const state = new Map<string, 1 | 2>(); // 1 = visiting, 2 = visited
  const stack: string[] = [];
  const cycles: string[][] = [];
  const reported = new Set<string>();

  function dfs(node: string): void {
    state.set(node, 1);
    stack.push(node);
    for (const next of edges.get(node) ?? []) {
      const nextState = state.get(next);
      if (nextState === 1) {
        const start = stack.indexOf(next);
        const cycle = [...stack.slice(start), next];
        const canonical = [...cycle.slice(0, -1)].sort().join("|");
        if (!reported.has(canonical)) {
          reported.add(canonical);
          cycles.push(cycle);
        }
      } else if (nextState === undefined) {
        dfs(next);
      }
    }
    stack.pop();
    state.set(node, 2);
  }

  for (const node of [...edges.keys()].sort()) {
    if (state.get(node) === undefined) {
      dfs(node);
    }
  }
  return cycles;
}

const DOMAIN_KEYWORDS: Array<{ key: string; label: string; pattern: RegExp }> = [
  {
    key: "serve-api",
    label: "Serve & API",
    pattern: /\b(serve|api|http|endpoint|route|etag|sse|poll|server|auth|token)\b/i,
  },
  {
    key: "web-ui",
    label: "Web UI & Views",
    pattern: /\b(web|ui|view|page|dashboard|sidebar|card|chart|timeline|mind.?map|drawer|theme|css|frontend)\b/i,
  },
  {
    key: "gate-verify",
    label: "Gate & Verification",
    pattern: /\b(gate|verify|verification|scenario|check|test|audit|lint|clippy|scorecard|judge)\b/i,
  },
  {
    key: "mission-backlog",
    label: "Mission & Backlog",
    pattern: /\b(mission|backlog|objective|feature.?map|mapping|rsi|roadmap|plan)\b/i,
  },
  {
    key: "agents-sessions",
    label: "Agents & Sessions",
    pattern: /\b(agent|session|worker|resident|task|supervisor|review|handoff|prompt)\b/i,
  },
  {
    key: "storage-postgres",
    label: "Storage & Postgres",
    pattern: /\b(store|postgres|sql|database|db|migration|schema|event|log|record|stream)\b/i,
  },
  {
    key: "deploy-ops",
    label: "Deploy & Runtime",
    pattern: /\b(deploy|ship|release|systemd|service|git|land|landing|branch|worktree|cli)\b/i,
  },
];

function extractTopic(feature: Feature): { key: string; label: string } | null {
  if (feature.tags.length > 0) {
    const tag = feature.tags[0];
    return {
      key: `tag:${tag}`,
      label: tag.replace(/[-_]+/g, " ").replace(/\b\w/g, (ch) => ch.toUpperCase()),
    };
  }

  const prefixMatch = feature.title.match(/^([A-Za-z][A-Za-z0-9 /_-]{1,26})(?::|\s+—\s+|\s+-\s+)/);
  if (prefixMatch) {
    const raw = prefixMatch[1].trim();
    const key = raw.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "");
    if (key.length >= 2 && key !== "objective") {
      return {
        key: `prefix:${key}`,
        label: raw.charAt(0).toUpperCase() + raw.slice(1),
      };
    }
  }

  if (feature.files.length > 0) {
    const parts = feature.files[0].split("/");
    if (parts.length >= 2) {
      const dir = `${parts[0]}/${parts[1]}`;
      return { key: `dir:${dir}`, label: dir };
    }
  }

  const text = `${feature.title} ${feature.summary ?? ""}`;
  for (const domain of DOMAIN_KEYWORDS) {
    if (domain.pattern.test(text)) {
      return { key: `domain:${domain.key}`, label: domain.label };
    }
  }

  return null;
}

function objectiveOrderKey(feature: Feature): number {
  if (feature.objectives.length > 0) {
    return Math.min(...feature.objectives);
  }
  const match = feature.id.match(/(\d+)/);
  return match ? Number(match[1]) : Number.MAX_SAFE_INTEGER;
}

function sortFeaturesDeterministically(features: Feature[]): Feature[] {
  return [...features].sort((a, b) => {
    const oa = objectiveOrderKey(a);
    const ob = objectiveOrderKey(b);
    if (oa !== ob) return oa - ob;
    return a.title.localeCompare(b.title) || a.id.localeCompare(b.id);
  });
}

function rangeLabel(missionId: number, slice: Feature[]): string {
  const first = slice[0];
  const last = slice[slice.length - 1];
  const firstObj = first.objectives[0];
  const lastObj = last.objectives[0];
  if (firstObj !== undefined && lastObj !== undefined) {
    const pad = (n: number) => `${missionId}/${String(n).padStart(3, "0")}`;
    return firstObj === lastObj ? `Objective ${pad(firstObj)}` : `Objectives ${pad(firstObj)}–${pad(lastObj)}`;
  }
  const a = (first.title[0] ?? "#").toUpperCase();
  const b = (last.title[0] ?? "#").toUpperCase();
  return a === b ? `Group ${a}` : `Group ${a}–${b}`;
}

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

  // Compute depths, stateCounts, totalFeatures, totalFiles, and descendantCount bottom-up.
  function populateMetrics(nodeId: string, depth: number): Set<string> {
    const node = nodes[nodeId];
    node.depth = depth;
    const counts = emptyStateCounts();
    const files = new Set<string>();
    let totalFeatures = 0;
    let descendantCount = 0;

    if (node.feature) {
      counts[node.feature.state] += 1;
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
      for (const file of childFiles) {
        files.add(file);
      }
      totalFeatures += child.totalFeatures;
      descendantCount += 1 + child.descendantCount;
    }

    node.stateCounts = counts;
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
      width: 600,
      height: 300,
      matchedIds,
      totalVisibleFeatures: 0,
    };
  }

  const totalTreeHeight = measure(tree.rootId);
  const positioned: PositionedMindMapNode[] = [];
  const nodeMap: Record<string, PositionedMindMapNode> = {};
  const hierarchyEdges: MindMapHierarchyEdge[] = [];
  let maxX = PADDING;
  let maxY = PADDING;
  let totalVisibleFeatures = 0;

  function place(nodeId: string, x: number, topY: number): void {
    const node = tree.nodes[nodeId];
    const dim = NODE_DIMENSIONS[node.nodeKind];
    const bandHeight = subtreeHeights.get(nodeId) ?? dim.height;
    const y = topY + (bandHeight - dim.height) / 2;
    const hasChildren = node.children.length > 0;
    const expanded = hasChildren && effectiveExpanded.has(nodeId);
    const collapsedCount = hasChildren && !expanded ? node.descendantCount : 0;
    const isMatch = matchedIds.has(nodeId);
    const isDimmed = hasSearch && !isMatch && !ancestorIds.has(nodeId);

    const entry: PositionedMindMapNode = {
      id: nodeId,
      node,
      x,
      y,
      width: dim.width,
      height: dim.height,
      expanded,
      hasChildren,
      collapsedCount,
      isMatch,
      isDimmed,
    };
    positioned.push(entry);
    nodeMap[nodeId] = entry;

    if (node.nodeKind === "feature") {
      totalVisibleFeatures += 1;
    }
    maxX = Math.max(maxX, x + dim.width);
    maxY = Math.max(maxY, y + dim.height);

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

  place(tree.rootId, PADDING, PADDING);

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
    width: Math.max(maxArcX + PADDING + 40, 680),
    height: Math.max(totalTreeHeight + PADDING * 2, maxY + PADDING, 360),
    matchedIds,
    totalVisibleFeatures,
  };
}

type SameColumnLaneTracker = {
  allocate(gutterKey: string, y1: number, y2: number, maxLanes?: number): number;
};

/** Allocates non-overlapping Y-interval lanes for same-column arcs sharing a gutter. */
function createSameColumnLaneTracker(): SameColumnLaneTracker {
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

function buildRelationCurve(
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

/** The mind map canvas's pan and zoom: the content's top-left corner sits at
 * `(x, y)` canvas pixels and is drawn at `scale`. */
export interface MindMapViewport {
  x: number;
  y: number;
  scale: number;
}

/** A point in canvas pixels, from the canvas's top-left corner. */
export interface CanvasPoint {
  x: number;
  y: number;
}

export const MIND_MAP_MIN_ZOOM = 0.28;
export const MIND_MAP_MAX_ZOOM = 1.9;

function clampZoom(scale: number): number {
  return Math.min(MIND_MAP_MAX_ZOOM, Math.max(MIND_MAP_MIN_ZOOM, scale));
}

/** Every pan and zoom is this one move: the content point under `from` ends
 * up under `to`, drawn at `scale` (kept within the zoom limits). A drag keeps
 * the scale, a wheel or button zoom has `from` equal to `to`, and a pinch
 * does both at once. */
export function moveViewport(
  origin: MindMapViewport,
  from: CanvasPoint,
  to: CanvasPoint,
  scale: number,
): MindMapViewport {
  const next = clampZoom(scale);
  const ratio = next / origin.scale;
  return {
    x: to.x - (from.x - origin.x) * ratio,
    y: to.y - (from.y - origin.y) * ratio,
    scale: next,
  };
}

/** How much one wheel event zooms: in proportion to its delta, so a
 * trackpad's stream of small deltas zooms smoothly where a fixed step per
 * event would leap, and a mouse notch (100 px) zooms about 15% in or 13% out.
 * A trackpad pinch arrives as small wheel deltas with `ctrlKey`: ten times as
 * sensitive. (d3-zoom's constants.) */
export function wheelZoomFactor(deltaY: number, deltaMode: number, ctrlKey: boolean): number {
  const perUnit = deltaMode === 1 ? 0.05 : deltaMode === 2 ? 1 : 0.002;
  return 2 ** (-deltaY * perUnit * (ctrlKey ? 10 : 1));
}

export type PointerDevice = "mouse" | "touch" | "pen";

/** A pointer on the page: which one, its device, and where it is in client
 * (viewport) pixels. */
export interface CanvasPointer {
  id: number;
  device: PointerDevice;
  x: number;
  y: number;
}

export type CanvasPointers = readonly [CanvasPointer, ...CanvasPointer[]];

/** The map as a gesture finds it: the viewport, and where the canvas's
 * top-left corner is on the page, in client pixels. */
export interface CanvasView {
  viewport: MindMapViewport;
  corner: CanvasPoint;
}

/** Where pointers took hold of the map: the viewport then, and the centre
 * (in canvas pixels) and spread of the first two pointers then. */
export interface CanvasHold {
  viewport: MindMapViewport;
  center: CanvasPoint;
  spread: number;
}

/** Pointers that hold the map. The content under the centre of the first
 * two follows that centre, and two pointers zoom by how far apart they are
 * now, compared with when they took hold (`hold`). A third is carried along.
 * Every step is measured from the hold, so a zoom held at a limit, two
 * fingers moving one after the other, or a spread passing through zero
 * loses nothing. `view` is the map as this gesture last left it: if the map
 * has changed since (a wheel, Fit, a zoom button, a refit, the canvas moving
 * on the page, another device), the pointers take hold of it again as it is. */
export interface CanvasGrip {
  pointers: CanvasPointers;
  hold: CanvasHold;
  view: CanvasView;
}

/** What one device's pointers are doing on the canvas. */
export type CanvasGesture =
  | { kind: "idle" }
  /** One pointer is down and has not moved past the tap slop from where it
   * went down (`from`). So far it is a click, and the browser delivers it
   * where it would anyway. */
  | { kind: "press"; pointer: CanvasPointer; from: CanvasPoint }
  /** A second pointer landed: the pointers hold the map but have not moved
   * it, so they take it from no other device yet. */
  | ({ kind: "still" } & CanvasGrip)
  /** The pointers move the map. */
  | ({ kind: "move" } & CanvasGrip);

/** The canvas's gestures, one per device: mouse, pen and touch. A device's
 * press or still pointers never disturb another's gesture, and at most one
 * device moves the map: the one that started moving it last. */
export type CanvasGestures = Readonly<Record<PointerDevice, CanvasGesture>>;

export const NO_GESTURES: CanvasGestures = { mouse: { kind: "idle" }, touch: { kind: "idle" }, pen: { kind: "idle" } };

/** How far a pointer moves before a press becomes a drag: a finger or a pen
 * wobbles more than a mouse, and a tap within it must still select its card. */
export const TAP_SLOP: Record<PointerDevice, number> = { mouse: 3, touch: 10, pen: 10 };

type GripGesture = Extract<CanvasGesture, CanvasGrip>;

function sameView(a: CanvasView, b: CanvasView): boolean {
  return (
    a.viewport.x === b.viewport.x &&
    a.viewport.y === b.viewport.y &&
    a.viewport.scale === b.viewport.scale &&
    a.corner.x === b.corner.x &&
    a.corner.y === b.corner.y
  );
}

function press(pointer: CanvasPointer): CanvasGesture {
  return { kind: "press", pointer, from: { x: pointer.x, y: pointer.y } };
}

function pointerSpan([a, b]: CanvasPointers, corner: CanvasPoint): { center: CanvasPoint; spread: number } {
  if (!b) return { center: { x: a.x - corner.x, y: a.y - corner.y }, spread: 0 };
  return {
    center: { x: (a.x + b.x) / 2 - corner.x, y: (a.y + b.y) / 2 - corner.y },
    spread: Math.hypot(b.x - a.x, b.y - a.y),
  };
}

/** The pointers take hold of the map as `view` shows it, where they are. */
function takeHold(kind: GripGesture["kind"], pointers: CanvasPointers, view: CanvasView): GripGesture {
  const { center, spread } = pointerSpan(pointers, view.corner);
  return { kind, pointers, hold: { viewport: view.viewport, center, spread }, view };
}

/** If `device` moves the map, any other device's move ends: its pointers do
 * nothing more until they press again. Presses and still pointers stay. */
function movesAlone(gestures: CanvasGestures, device: PointerDevice): CanvasGestures {
  if (gestures[device].kind !== "move") return gestures;
  const next = { ...gestures };
  for (const other of Object.keys(next) as PointerDevice[]) {
    if (other !== device && next[other].kind === "move") next[other] = { kind: "idle" };
  }
  return next;
}

/** A pointer went down on the canvas. A primary pointer is a new press; if
 * its device's gesture was still going, that gesture's release was never
 * seen. Another pointer of a device that is already pressing or holding the
 * map joins it, and all its pointers take hold of the map where they are:
 * still after a press, moving if they were. A landing moves nothing. */
export function gesturePointerDown(
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  primary: boolean,
  view: CanvasView,
): CanvasGestures {
  const gesture = gestures[pointer.device];
  const next: CanvasGesture =
    primary || gesture.kind === "idle"
      ? press(pointer)
      : gesture.kind === "press"
        ? takeHold("still", [gesture.pointer, pointer], view)
        : takeHold(gesture.kind, [...gesture.pointers, pointer], view);
  return { ...gestures, [pointer.device]: next };
}

function step(
  gesture: CanvasGesture,
  pointer: CanvasPointer,
  view: CanvasView,
): { gesture: CanvasGesture; viewport: MindMapViewport | null } {
  switch (gesture.kind) {
    case "idle":
      return { gesture, viewport: null };
    case "press": {
      if (pointer.id !== gesture.pointer.id) return { gesture, viewport: null };
      const { from } = gesture;
      if (Math.hypot(pointer.x - from.x, pointer.y - from.y) < TAP_SLOP[pointer.device]) {
        return { gesture: { ...gesture, pointer }, viewport: null };
      }
      // Past the slop: a drag that holds the map where the pointer went down,
      // so it moves the map exactly as far as the pointer has moved.
      return step(takeHold("still", [{ ...pointer, ...from }], view), pointer, view);
    }
    case "still":
    case "move": {
      const index = gesture.pointers.findIndex((held) => held.id === pointer.id);
      if (index < 0) return { gesture, viewport: null };
      const was = gesture.pointers[index];
      const [first, ...rest] = gesture.pointers.map((held) => (held.id === pointer.id ? pointer : held));
      const pointers: CanvasPointers = [first, ...rest];
      // The map moves only when one of the first two pointers moves: a third
      // is carried along, and an event that moves no pointer (a change of
      // pressure) moves nothing.
      if (index > 1 || (was.x === pointer.x && was.y === pointer.y)) {
        return { gesture: { ...gesture, pointers }, viewport: null };
      }
      // Take hold of the map again, as it is and where the pointers were, and
      // apply this move from there: when something else moved the map since
      // this gesture did, or when two pointers took hold at one point, which
      // gives no spread to pinch from.
      const regrip = !sameView(view, gesture.view) || (gesture.pointers.length > 1 && gesture.hold.spread === 0);
      const { hold } = regrip ? takeHold(gesture.kind, gesture.pointers, view) : gesture;
      const { center, spread } = pointerSpan(pointers, view.corner);
      const scale = hold.spread > 0 ? (hold.viewport.scale * spread) / hold.spread : hold.viewport.scale;
      const viewport = moveViewport(hold.viewport, hold.center, center, scale);
      return { gesture: { kind: "move", pointers, hold, view: { viewport, corner: view.corner } }, viewport };
    }
  }
}

/** A pointer moved: the gestures after it, and where the map goes if it
 * moves. Pointers that start moving the map take it from any other device. */
export function gesturePointerMove(
  gestures: CanvasGestures,
  pointer: CanvasPointer,
  view: CanvasView,
): { gestures: CanvasGestures; viewport: MindMapViewport | null } {
  const { gesture, viewport } = step(gestures[pointer.device], pointer, view);
  return { gestures: movesAlone({ ...gestures, [pointer.device]: gesture }, pointer.device), viewport };
}

function release(gesture: CanvasGesture, pointerId: number, view: CanvasView): CanvasGesture {
  switch (gesture.kind) {
    case "idle":
      return gesture;
    case "press":
      return gesture.pointer.id === pointerId ? { kind: "idle" } : gesture;
    case "still":
    case "move": {
      if (!gesture.pointers.some((held) => held.id === pointerId)) return gesture;
      const [first, ...rest] = gesture.pointers.filter((held) => held.id !== pointerId);
      return first ? takeHold(gesture.kind, [first, ...rest], view) : { kind: "idle" };
    }
  }
}

/** A pointer went up or was cancelled. Its device's other pointers take
 * hold of the map again, where they are. */
export function gesturePointerUp(gestures: CanvasGestures, pointer: CanvasPointer, view: CanvasView): CanvasGestures {
  return { ...gestures, [pointer.device]: release(gestures[pointer.device], pointer.id, view) };
}

/** A device's gesture is over without a release: its pointer pressed again
 * somewhere else, or the page lost focus, so the release was missed; or the
 * control it pressed left the page. */
export function gestureEnd(gestures: CanvasGestures, device: PointerDevice): CanvasGestures {
  return gestures[device].kind === "idle" ? gestures : { ...gestures, [device]: { kind: "idle" } };
}

/** What `Esc` does on the mind map: close the floating inspector first, then
 * leave fullscreen. Another layer that already handled the key (a modal, a
 * cleared search) wins, so the map never steals its `Esc`. */
export type MindMapEscapeAction = "close_inspector" | "exit_fullscreen" | "none";

export function mindMapEscapeAction(state: {
  fullscreen: boolean;
  inspectorOpen: boolean;
  handledElsewhere: boolean;
}): MindMapEscapeAction {
  if (!state.fullscreen || state.handledElsewhere) return "none";
  return state.inspectorOpen ? "close_inspector" : "exit_fullscreen";
}

export type SpineWorkSignal =
  | {
      kind: "blocked";
      blockerKind: string;
      reason: string | null;
      taskId: number | null;
      agentId: string | null;
      sessionId: string | null;
    }
  | {
      kind: "active_owner";
      taskId: number | null;
      agentId: string | null;
      sessionId: string | null;
      taskState: string;
      activeTaskCount: number;
    }
  | {
      kind: "active_tasks";
      taskId: number | null;
      agentId: string | null;
      sessionId: string | null;
      taskState: string;
      activeTaskCount: number;
    }
  | {
      kind: "recent_owner";
      taskId: number | null;
      agentId: string | null;
      sessionId: string | null;
      taskState: string;
    }
  | { kind: "unowned" }
  | { kind: "idle" };

export type DependencyEdgeKind = "depends_on" | "blocked_by" | "blocks" | "required_by";

export interface SpineDependencyLink {
  viaFeatureId: string;
  edgeKind: DependencyEdgeKind;
  label: string | null;
}

export interface SpineDependencyNode {
  feature: Feature;
  depth: number;
  proximity: "direct" | "transitive";
  links: SpineDependencyLink[];
  workSignal: SpineWorkSignal;
  sessionId: string | null;
}

export interface ActiveSpineNode {
  feature: Feature;
  role: "focused" | "in_flight" | "non_live" | "live_reference";
  workSignal: SpineWorkSignal;
  sessionId: string | null;
  directUpstreamCount: number;
  directDownstreamCount: number;
}

export interface ActiveSpineSummary {
  totalFeatures: number;
  liveCount: number;
  nonLiveCount: number;
  spineCount: number;
  upstreamCount: number;
  downstreamCount: number;
  directUpstreamCount: number;
  directDownstreamCount: number;
  cycleGuardedEdges: number;
}

export type ActiveSpineModel =
  | {
      kind: "empty";
      missionId: number;
      focusId: null;
      spine: [];
      upstream: [];
      downstream: [];
      summary: ActiveSpineSummary;
    }
  | {
      kind: "focused";
      missionId: number;
      focusId: string;
      spine: ActiveSpineNode[];
      upstream: SpineDependencyNode[];
      downstream: SpineDependencyNode[];
      summary: ActiveSpineSummary;
    }
  | {
      kind: "active_work";
      missionId: number;
      focusId: null;
      spine: ActiveSpineNode[];
      upstream: SpineDependencyNode[];
      downstream: SpineDependencyNode[];
      summary: ActiveSpineSummary;
    }
  | {
      kind: "all_live";
      missionId: number;
      focusId: null;
      spine: ActiveSpineNode[];
      upstream: SpineDependencyNode[];
      downstream: SpineDependencyNode[];
      summary: ActiveSpineSummary;
    };

const TERMINAL_TASK_STATES = new Set([
  "done",
  "completed",
  "cancelled",
  "canceled",
  "landed",
  "closed",
  "failed",
]);

function signalSessionId(signal: SpineWorkSignal): string | null {
  switch (signal.kind) {
    case "blocked":
    case "active_owner":
    case "active_tasks":
    case "recent_owner":
      return signal.sessionId;
    case "unowned":
    case "idle":
      return null;
  }
}

function sessionForTask(
  feature: Feature,
  taskId: number | null,
  directSessionId: string | null,
): string | null {
  if (directSessionId !== null) return directSessionId;
  if (taskId === null) return null;
  const matched = feature.evidence.tasks.find((task) => task.id === taskId);
  return matched?.session_id ?? null;
}

function deriveSpineWorkSignal(feature: Feature): SpineWorkSignal {
  const sortedTasks = [...feature.evidence.tasks].sort(
    (a, b) => (b.updated_at_ms ?? 0) - (a.updated_at_ms ?? 0) || (b.id ?? 0) - (a.id ?? 0),
  );
  const activeTasks = sortedTasks.filter(
    (task) => !TERMINAL_TASK_STATES.has(task.state.trim().toLowerCase()),
  );
  const newestActive = activeTasks[0] ?? null;

  if (feature.blocked !== null) {
    return {
      kind: "blocked",
      blockerKind: feature.blocked.kind,
      reason: feature.blocked.reason,
      taskId: feature.blocked.task,
      agentId: feature.blocked.agent_id,
      sessionId: sessionForTask(feature, feature.blocked.task, feature.blocked.session_id),
    };
  }
  if (feature.owner !== null) {
    return {
      kind: "active_owner",
      taskId: feature.owner.task,
      agentId: feature.owner.agent_id,
      sessionId: sessionForTask(feature, feature.owner.task, feature.owner.session_id),
      taskState: feature.owner.state,
      activeTaskCount: Math.max(1, activeTasks.length),
    };
  }
  if (activeTasks.length > 0 && newestActive) {
    return {
      kind: "active_tasks",
      taskId: newestActive.id,
      agentId: newestActive.agent_id,
      sessionId: newestActive.session_id ?? null,
      taskState: newestActive.state,
      activeTaskCount: activeTasks.length,
    };
  }
  if (feature.last_owner !== null) {
    return {
      kind: "recent_owner",
      taskId: feature.last_owner.task,
      agentId: feature.last_owner.agent_id,
      sessionId: sessionForTask(feature, feature.last_owner.task, feature.last_owner.session_id),
      taskState: feature.last_owner.state,
    };
  }
  if (feature.unowned) {
    return { kind: "unowned" };
  }
  return { kind: "idle" };
}

function spinePriorityRank(feature: Feature, signal: SpineWorkSignal): number {
  if (signal.kind === "blocked") return 0;
  if (signal.kind === "active_owner") return 1;
  if (signal.kind === "active_tasks") return 2;
  if (feature.state === "verified") return 3;
  if (feature.state === "implemented") return 4;
  if (feature.state === "planned") return 5;
  return 6;
}

function isInFlightFeature(feature: Feature, signal: SpineWorkSignal): boolean {
  return (
    feature.blocked !== null ||
    feature.owner !== null ||
    signal.kind === "active_tasks" ||
    feature.state === "implemented" ||
    feature.state === "verified"
  );
}

interface RawSpineNeighbor {
  nextId: string;
  edgeKind: DependencyEdgeKind;
  viaFeatureId: string;
  label: string | null;
}

function directNeighbors(
  featureId: string,
  direction: "upstream" | "downstream",
  relationIndex: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
): RawSpineNeighbor[] {
  const edges: RawSpineNeighbor[] = [];
  const outgoing = relationIndex.outgoing[featureId] ?? [];
  const incoming = relationIndex.incoming[featureId] ?? [];

  if (direction === "upstream") {
    for (const rel of outgoing) {
      if (rel.kind === "depends_on" && byId.has(rel.target)) {
        edges.push({
          nextId: rel.target,
          edgeKind: "depends_on",
          viaFeatureId: featureId,
          label: rel.label,
        });
      }
    }
    for (const rel of incoming) {
      if (rel.kind === "blocks" && byId.has(rel.source)) {
        edges.push({
          nextId: rel.source,
          edgeKind: "blocked_by",
          viaFeatureId: featureId,
          label: rel.label,
        });
      }
    }
  } else {
    for (const rel of incoming) {
      if (rel.kind === "depends_on" && byId.has(rel.source)) {
        edges.push({
          nextId: rel.source,
          edgeKind: "required_by",
          viaFeatureId: featureId,
          label: rel.label,
        });
      }
    }
    for (const rel of outgoing) {
      if (rel.kind === "blocks" && byId.has(rel.target)) {
        edges.push({
          nextId: rel.target,
          edgeKind: "blocks",
          viaFeatureId: featureId,
          label: rel.label,
        });
      }
    }
  }

  return edges.sort(
    (a, b) =>
      a.nextId.localeCompare(b.nextId) ||
      a.edgeKind.localeCompare(b.edgeKind) ||
      a.viaFeatureId.localeCompare(b.viaFeatureId),
  );
}

function uniqueNeighborFeatureCount(
  featureId: string,
  direction: "upstream" | "downstream",
  relationIndex: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
): number {
  const unique = new Set<string>();
  for (const edge of directNeighbors(featureId, direction, relationIndex, byId)) {
    if (edge.nextId !== featureId) {
      unique.add(edge.nextId);
    }
  }
  return unique.size;
}

function countReachableCycleEdges(
  spineIds: ReadonlyArray<string>,
  direction: "upstream" | "downstream",
  relationIndex: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
): number {
  const color = new Map<string, 1 | 2>(); // 1 = visiting (on active recursion stack), 2 = visited
  let backEdges = 0;

  function dfs(nodeId: string): void {
    color.set(nodeId, 1);
    for (const edge of directNeighbors(nodeId, direction, relationIndex, byId)) {
      const nextColor = color.get(edge.nextId);
      if (nextColor === 1) {
        // Real back-edge into an active ancestor on the DFS stack (including self-loops).
        backEdges += 1;
      } else if (nextColor === undefined) {
        dfs(edge.nextId);
      }
      // `nextColor === 2` is a DAG cross/forward edge — never a cycle.
    }
    color.set(nodeId, 2);
  }

  for (const rootId of spineIds) {
    if (color.get(rootId) === undefined) {
      dfs(rootId);
    }
  }
  return backEdges;
}

function collectSpineDependencies(
  spineIds: ReadonlyArray<string>,
  direction: "upstream" | "downstream",
  relationIndex: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
  signalsById: ReadonlyMap<string, SpineWorkSignal>,
): { nodes: SpineDependencyNode[]; cycleGuardedEdges: number } {
  const spineSet = new Set(spineIds);
  const visitedDepth = new Map<string, number>();
  const linksById = new Map<string, SpineDependencyLink[]>();
  const queue: Array<{ id: string; depth: number }> = [];

  for (const id of spineIds) {
    visitedDepth.set(id, 0);
    queue.push({ id, depth: 0 });
  }

  for (let head = 0; head < queue.length; head += 1) {
    const { id: currId, depth } = queue[head];
    const neighbors = directNeighbors(currId, direction, relationIndex, byId);
    for (const edge of neighbors) {
      const nextId = edge.nextId;
      if (nextId === currId || spineSet.has(nextId)) {
        continue;
      }

      const nextDepth = depth + 1;
      const link: SpineDependencyLink = {
        viaFeatureId: edge.viaFeatureId,
        edgeKind: edge.edgeKind,
        label: edge.label,
      };

      const prevDepth = visitedDepth.get(nextId);
      if (prevDepth !== undefined) {
        if (prevDepth === nextDepth) {
          const existing = linksById.get(nextId) ?? [];
          const duplicate = existing.some(
            (item) =>
              item.viaFeatureId === link.viaFeatureId &&
              item.edgeKind === link.edgeKind &&
              item.label === link.label,
          );
          if (!duplicate) {
            existing.push(link);
            linksById.set(nextId, existing);
          }
        }
        continue;
      }

      visitedDepth.set(nextId, nextDepth);
      linksById.set(nextId, [link]);
      queue.push({ id: nextId, depth: nextDepth });
    }
  }

  const cycleGuardedEdges = countReachableCycleEdges(
    spineIds,
    direction,
    relationIndex,
    byId,
  );

  const collected: SpineDependencyNode[] = [];
  for (const [id, depth] of visitedDepth.entries()) {
    if (spineSet.has(id) || depth <= 0) continue;
    const feature = byId.get(id);
    if (!feature) continue;
    const workSignal = signalsById.get(id) ?? deriveSpineWorkSignal(feature);
    collected.push({
      feature,
      depth,
      proximity: depth === 1 ? "direct" : "transitive",
      links: linksById.get(id) ?? [],
      workSignal,
      sessionId: signalSessionId(workSignal),
    });
  }

  collected.sort((a, b) => {
    if (a.depth !== b.depth) return a.depth - b.depth;
    const rankDiff =
      spinePriorityRank(a.feature, a.workSignal) -
      spinePriorityRank(b.feature, b.workSignal);
    if (rankDiff !== 0) return rankDiff;
    const objDiff = objectiveOrderKey(a.feature) - objectiveOrderKey(b.feature);
    if (objDiff !== 0) return objDiff;
    return (
      a.feature.title.localeCompare(b.feature.title) ||
      a.feature.id.localeCompare(b.feature.id)
    );
  });

  return { nodes: collected, cycleGuardedEdges };
}

/** Derive the closed Active-Spine tri-column projection for a mission without
 * ever recomputing or mutating server-owned feature state booleans. */
export function buildActiveSpineModel(
  mission: FeatureMission,
  relationIndex: RelationIndex,
  focusId: string | null = null,
): ActiveSpineModel {
  const byId = new Map<string, Feature>(mission.features.map((f) => [f.id, f]));
  const totalFeatures = mission.features.length;
  const liveCount = mission.features.filter((f) => f.state === "live").length;
  const nonLiveCount = totalFeatures - liveCount;

  if (totalFeatures === 0) {
    return {
      kind: "empty",
      missionId: mission.id,
      focusId: null,
      spine: [],
      upstream: [],
      downstream: [],
      summary: {
        totalFeatures: 0,
        liveCount: 0,
        nonLiveCount: 0,
        spineCount: 0,
        upstreamCount: 0,
        downstreamCount: 0,
        directUpstreamCount: 0,
        directDownstreamCount: 0,
        cycleGuardedEdges: 0,
      },
    };
  }

  const signalsById = new Map<string, SpineWorkSignal>();
  for (const feature of mission.features) {
    signalsById.set(feature.id, deriveSpineWorkSignal(feature));
  }

  const focusedFeature = focusId !== null ? (byId.get(focusId) ?? null) : null;
  let kind: "focused" | "active_work" | "all_live";
  let role: ActiveSpineNode["role"];
  let seedFeatures: Feature[];

  if (focusedFeature !== null) {
    kind = "focused";
    role = "focused";
    seedFeatures = [focusedFeature];
  } else {
    const nonLive = mission.features.filter((f) => f.state !== "live");
    if (nonLive.length === 0) {
      kind = "all_live";
      role = "live_reference";
      const leafLive = mission.features.filter((f) => f.kind !== "domain");
      seedFeatures = leafLive.length > 0 ? leafLive : mission.features;
    } else {
      kind = "active_work";
      const leafNonLive = nonLive.filter((f) => f.kind !== "domain");
      const candidates = leafNonLive.length > 0 ? leafNonLive : nonLive;
      const inFlight = candidates.filter((f) =>
        isInFlightFeature(f, signalsById.get(f.id) ?? deriveSpineWorkSignal(f)),
      );
      if (inFlight.length > 0) {
        role = "in_flight";
        seedFeatures = inFlight;
      } else {
        role = "non_live";
        seedFeatures = candidates;
      }
    }
  }

  const spineNodes: ActiveSpineNode[] = seedFeatures.map((feature) => {
    const workSignal = signalsById.get(feature.id) ?? deriveSpineWorkSignal(feature);
    return {
      feature,
      role,
      workSignal,
      sessionId: signalSessionId(workSignal),
      directUpstreamCount: uniqueNeighborFeatureCount(feature.id, "upstream", relationIndex, byId),
      directDownstreamCount: uniqueNeighborFeatureCount(
        feature.id,
        "downstream",
        relationIndex,
        byId,
      ),
    };
  });

  spineNodes.sort((a, b) => {
    const rankDiff =
      spinePriorityRank(a.feature, a.workSignal) -
      spinePriorityRank(b.feature, b.workSignal);
    if (rankDiff !== 0) return rankDiff;
    if (a.directDownstreamCount !== b.directDownstreamCount) {
      return b.directDownstreamCount - a.directDownstreamCount;
    }
    const objDiff = objectiveOrderKey(a.feature) - objectiveOrderKey(b.feature);
    if (objDiff !== 0) return objDiff;
    return (
      a.feature.title.localeCompare(b.feature.title) ||
      a.feature.id.localeCompare(b.feature.id)
    );
  });

  const spineIds = spineNodes.map((node) => node.feature.id);
  const upstreamResult = collectSpineDependencies(
    spineIds,
    "upstream",
    relationIndex,
    byId,
    signalsById,
  );
  const downstreamResult = collectSpineDependencies(
    spineIds,
    "downstream",
    relationIndex,
    byId,
    signalsById,
  );

  const summary: ActiveSpineSummary = {
    totalFeatures,
    liveCount,
    nonLiveCount,
    spineCount: spineNodes.length,
    upstreamCount: upstreamResult.nodes.length,
    downstreamCount: downstreamResult.nodes.length,
    directUpstreamCount: upstreamResult.nodes.filter((n) => n.proximity === "direct").length,
    directDownstreamCount: downstreamResult.nodes.filter((n) => n.proximity === "direct").length,
    cycleGuardedEdges: upstreamResult.cycleGuardedEdges + downstreamResult.cycleGuardedEdges,
  };

  if (kind === "focused" && focusedFeature !== null) {
    return {
      kind: "focused",
      missionId: mission.id,
      focusId: focusedFeature.id,
      spine: spineNodes,
      upstream: upstreamResult.nodes,
      downstream: downstreamResult.nodes,
      summary,
    };
  }
  if (kind === "all_live") {
    return {
      kind: "all_live",
      missionId: mission.id,
      focusId: null,
      spine: spineNodes,
      upstream: upstreamResult.nodes,
      downstream: downstreamResult.nodes,
      summary,
    };
  }
  return {
    kind: "active_work",
    missionId: mission.id,
    focusId: null,
    spine: spineNodes,
    upstream: upstreamResult.nodes,
    downstream: downstreamResult.nodes,
    summary,
  };
}

/** A dependency chip on an Active Spine card, in words a person can read: the
 * relation from the card's capability to `viaFeatureId`, named by the via
 * capability's localized title. `title` keeps the raw id for tooltips. */
export function spineLinkText(
  link: SpineDependencyLink,
  featuresById: ReadonlyMap<string, Pick<Feature, "title" | "title_zh">>,
  locale: FeatureLocale,
): { relation: string; target: string; text: string; title: string } {
  const relation = spineEdgeLabel(link.edgeKind, locale);
  const via = featuresById.get(link.viaFeatureId);
  const target = via
    ? locale === "zh" && via.title_zh
      ? via.title_zh
      : via.title
    : link.viaFeatureId;
  const title = [
    `${relation} · ${target}`,
    via && target !== via.title ? via.title : null,
    link.label,
  ]
    .filter(Boolean)
    .join("\n");
  return { relation, target, text: `${relation} · ${target}`, title };
}

/** The relation a card's capability holds to the spine capability it reaches
 * through: upstream cards are prerequisites of (or block) it, downstream cards
 * are unlocked (or blocked) by it. */
export function spineEdgeLabel(kind: DependencyEdgeKind, locale: FeatureLocale): string {
  switch (kind) {
    case "depends_on":
      return locale === "zh" ? "前置依赖" : "prerequisite of";
    case "blocked_by":
      return locale === "zh" ? "阻塞" : "blocks";
    case "blocks":
      return locale === "zh" ? "被其阻塞" : "blocked by";
    case "required_by":
      return locale === "zh" ? "解锁自" : "unlocked by";
  }
}

/** A spine card's work signal in one localized line (tone stays in the view). */
const TASK_STATE_ZH: Record<string, string> = {
  assigned: "待执行",
  delivered: "执行中",
  reported: "已提交",
  revise: "已打回",
  accepted: "已验收",
  landing: "落地中",
  landed: "已落地",
  cancelled: "已取消",
};

const BLOCKER_KIND_ZH: Record<string, string> = {
  mission_halted: "任务阻断",
  mission_paused: "任务暂停",
  main_red: "主干变红",
  sent_back: "已打回",
  cancelled: "已取消",
  accepted_without_landing: "未经门禁验收",
};

const BLOCKER_KIND_EN: Record<string, string> = {
  mission_halted: "mission halted",
  mission_paused: "mission paused",
  main_red: "main is red",
  sent_back: "sent back",
  cancelled: "cancelled",
  accepted_without_landing: "accepted outside a gate",
};

export function spineWorkSignalText(signal: SpineWorkSignal, locale: FeatureLocale): string {
  const zh = locale === "zh";
  const task = (id: number | null, prefix: string) =>
    id === null ? "" : ` · ${prefix}${id}`;
  switch (signal.kind) {
    case "blocked":
      return zh
        ? `已阻塞（${BLOCKER_KIND_ZH[signal.blockerKind] ?? signal.blockerKind}）${signal.reason ? `：${signal.reason}` : ""}`
        : `blocked (${BLOCKER_KIND_EN[signal.blockerKind] ?? signal.blockerKind})${signal.reason ? `: ${signal.reason}` : ""}`;
    case "active_owner":
      return zh
        ? `推进中 · ${signal.agentId ?? "负责人"}${task(signal.taskId, "任务 #")}（${TASK_STATE_ZH[signal.taskState] ?? signal.taskState}）`
        : `in progress · ${signal.agentId ?? "owner"}${task(signal.taskId, "task #")} (${signal.taskState})`;
    case "active_tasks":
      return zh
        ? `在途任务 ${signal.activeTaskCount} 个${task(signal.taskId, "#")}${signal.agentId ? `（${signal.agentId}）` : ""}`
        : `${signal.activeTaskCount} active task${signal.activeTaskCount === 1 ? "" : "s"}${task(signal.taskId, "#")}${signal.agentId ? ` (${signal.agentId})` : ""}`;
    case "recent_owner":
      return zh
        ? `最近负责人：${signal.agentId ?? "智能体"}${task(signal.taskId, "#")}（${TASK_STATE_ZH[signal.taskState] ?? signal.taskState}）`
        : `last owner: ${signal.agentId ?? "agent"}${task(signal.taskId, "#")} (${signal.taskState})`;
    case "unowned":
      return zh ? "待认领 · 暂无在途任务" : "unowned · no task in flight";
    case "idle":
      return zh ? "空闲" : "idle";
  }
}

/** A mind-map node's display title in `locale`: a capability's localized
 * title, the mission's localized heading, a state cluster's state, and the
 * layout's own range / general-group labels in Chinese. Topic labels come from
 * capability ids and stay as they are. */
export function mindMapNodeTitle(
  node: Pick<MindMapTreeNode, "nodeKind" | "title" | "feature" | "clusterState">,
  locale: FeatureLocale,
  missionHeading?: string,
): string {
  if (node.feature) {
    return locale === "zh" && node.feature.title_zh ? node.feature.title_zh : node.feature.title;
  }
  if (node.nodeKind === "mission") {
    const heading = firstLine(missionHeading ?? "");
    return heading || node.title;
  }
  if (node.clusterState) {
    return locale === "zh" ? STATE_ZH_LABEL[node.clusterState] : STATE_INFO[node.clusterState].label;
  }
  if (locale !== "zh") return node.title;
  if (node.title === "General Capabilities") return "通用能力";
  const range = /^Objectives? (.+)$/.exec(node.title);
  if (range) return `目标 ${range[1]}`;
  const group = /^Group (.+)$/.exec(node.title);
  if (group) return `分组 ${group[1]}`;
  return node.title;
}

const STATE_ZH_LABEL: Record<FeatureState, string> = {
  planned: "规划中",
  implemented: "已实现",
  verified: "已验证",
  live: "已上线",
};

/** A rectangle in canvas pixels, from the canvas's top-left corner. */
export interface CanvasRect {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** The part of a `width` x `height` canvas an inspector overlay leaves in
 * view. `overlay` is the overlay's box relative to the canvas: a panel on
 * the right leaves the strip left of it, a sheet from the bottom the strip
 * above it; none, or one that covers it all, leaves the whole canvas. */
export function visibleCanvasRect(
  width: number,
  height: number,
  overlay: CanvasRect | null,
): CanvasRect {
  const whole = { x: 0, y: 0, width, height };
  if (overlay === null) return whole;
  if (overlay.x > 0 && overlay.x < width) return { x: 0, y: 0, width: overlay.x, height };
  if (overlay.y > 0 && overlay.y < height) return { x: 0, y: 0, width, height: overlay.y };
  return whole;
}

/** The viewport that shows `box` (map content pixels) inside `visible`:
 * `"if-hidden"` keeps the viewport when the box is already in view, `margin`
 * pixels in from each edge; otherwise, and always with `"center"`, the box
 * is centred in `visible`. `"center"` also zooms in to at least
 * `minScale`. The scale never changes otherwise. */
export function revealViewport(
  viewport: MindMapViewport,
  box: CanvasRect,
  visible: CanvasRect,
  mode: "if-hidden" | "center",
  margin = 24,
  minScale = 0.85,
): MindMapViewport {
  const scale = mode === "center" ? Math.max(viewport.scale, minScale) : viewport.scale;
  if (mode === "if-hidden") {
    const left = viewport.x + box.x * scale;
    const top = viewport.y + box.y * scale;
    const right = left + box.width * scale;
    const bottom = top + box.height * scale;
    if (
      left >= visible.x + margin &&
      top >= visible.y + margin &&
      right <= visible.x + visible.width - margin &&
      bottom <= visible.y + visible.height - margin
    ) {
      return viewport;
    }
  }
  return {
    scale,
    x: visible.x + visible.width / 2 - (box.x + box.width / 2) * scale,
    y: visible.y + visible.height / 2 - (box.y + box.height / 2) * scale,
  };
}

/** The cross-cutting relation arcs to draw: every one when asked for all,
 * else only those into or out of the node in focus (hovered or selected),
 * and none with nothing in focus. */
export function focusedRelationEdges<T extends { sourceId: string; targetId: string }>(
  edges: readonly T[],
  focusId: string | null,
  showAll: boolean,
): readonly T[] {
  if (showAll) return edges;
  if (focusId === null) return [];
  return edges.filter((edge) => edge.sourceId === focusId || edge.targetId === focusId);
}
