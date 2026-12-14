import type { Feature, FeatureState, RelationKind, SingleTruthCounts } from "../features.ts";

export interface RelationMeta {
  label: string;
  inverseLabel: string;
  strokeVar: string;
  badgeClass: string;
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
  stateCounts: Record<FeatureState, number>;
  truthCounts: SingleTruthCounts;
  totalFeatures: number;
  totalFiles: number;
  descendantCount: number;
  children: string[];
  parentId: string | null;
  depth: number;
  clusterState?: FeatureState | null;
}

export interface FeatureMindMapTree {
  rootId: string;
  nodes: Record<string, MindMapTreeNode>;
  featureIds: string[];
  hasExplicitHierarchy: boolean;
  effectiveGrouping: "explicit" | "flat" | "topic" | "state";
}

export interface FileIndex {
  fileToFeatures: Record<string, Feature[]>;
  sharedFiles: Record<string, Feature[]>;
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
  compact?: boolean;
  id: string;
  node: MindMapTreeNode;
  x: number;
  y: number;
  width: number;
  height: number;
  expanded: boolean;
  hasChildren: boolean;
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
  bundleCount?: number;
  path: string;
  labelX: number;
  labelY: number;
}

export interface MindMapLayout {
  bounds: { x: number; y: number; width: number; height: number };
  nodes: PositionedMindMapNode[];
  nodeMap: Record<string, PositionedMindMapNode>;
  hierarchyEdges: MindMapHierarchyEdge[];
  relationEdges: MindMapRelationEdge[];
  hiddenRelationCount: number;
  width: number;
  height: number;
  matchedIds: Set<string>;
  totalVisibleFeatures: number;
}

export interface BuildTreeOptions {
  groupingMode?: GraphGroupingMode;
  maxDirectChildren?: number;
}

export interface LayoutOptions {
  portrait?: boolean;
  expandedIds: Set<string>;
  searchQuery?: string;
  highlightIds?: ReadonlySet<string> | null;
  activeRelationKinds?: Set<RelationKind>;
  relationIndex?: RelationIndex;
}
