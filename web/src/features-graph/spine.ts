// Active-spine work model: signals, dependencies, and localized labels.

import {
  STATE_INFO,
  type Feature,
  type FeatureLocale,
  type FeatureMission,
  type FeatureState,
} from "../features.ts";
import { firstLine, objectiveOrderKey } from "./edges.ts";
import { type MindMapTreeNode, type RelationIndex } from "./types.ts";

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

function isLiveFeature(feature: Pick<Feature, "state" | "single_truth">): boolean {
  if (feature.single_truth.kind === "unverified_live_drift") return false;
  return feature.state === "live" || feature.single_truth.kind === "live";
}

function spinePriorityRank(feature: Feature, signal: SpineWorkSignal): number {
  if (signal.kind === "blocked") return 0;
  if (feature.single_truth.kind === "unverified_live_drift") return 1;
  if (signal.kind === "active_owner") return 2;
  if (signal.kind === "active_tasks") return 3;
  if (feature.state === "verified" || feature.single_truth.kind === "verified") return 4;
  if (feature.state === "implemented") return 5;
  if (feature.state === "planned") return 6;
  return 7;
}

function isInFlightFeature(feature: Feature, signal: SpineWorkSignal): boolean {
  return (
    feature.blocked !== null ||
    feature.owner !== null ||
    signal.kind === "active_tasks" ||
    feature.single_truth.kind === "unverified_live_drift" ||
    feature.single_truth.kind === "verified" ||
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
  const liveCount = mission.features.filter(isLiveFeature).length;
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
    const nonLive = mission.features.filter((f) => !isLiveFeature(f));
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
