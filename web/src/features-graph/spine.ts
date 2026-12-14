import {
  STATE_INFO,
  type Feature,
  type FeatureLocale,
  type FeatureMission,
  type FeatureState,
} from "../features.ts";
import { firstLine, objectiveOrderKey } from "./edges.ts";
import type { MindMapTreeNode, RelationIndex } from "./types.ts";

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

const signalSessionId = (s: SpineWorkSignal): string | null =>
  s.kind === "unowned" || s.kind === "idle" ? null : s.sessionId;

const sessionForTask = (f: Feature, taskId: number | null, direct: string | null): string | null =>
  direct ??
  (taskId === null ? null : (f.evidence.tasks.find((t) => t.id === taskId)?.session_id ?? null));

function deriveSpineWorkSignal(f: Feature): SpineWorkSignal {
  const active = [...f.evidence.tasks]
    .sort((a, b) => (b.updated_at_ms ?? 0) - (a.updated_at_ms ?? 0) || (b.id ?? 0) - (a.id ?? 0))
    .filter((t) => !TERMINAL_TASK_STATES.has(t.state.trim().toLowerCase()));
  if (f.blocked) {
    return {
      kind: "blocked",
      blockerKind: f.blocked.kind,
      reason: f.blocked.reason,
      taskId: f.blocked.task,
      agentId: f.blocked.agent_id,
      sessionId: sessionForTask(f, f.blocked.task, f.blocked.session_id),
    };
  }
  if (f.owner) {
    return {
      kind: "active_owner",
      taskId: f.owner.task,
      agentId: f.owner.agent_id,
      sessionId: sessionForTask(f, f.owner.task, f.owner.session_id),
      taskState: f.owner.state,
      activeTaskCount: Math.max(1, active.length),
    };
  }
  if (active[0]) {
    return {
      kind: "active_tasks",
      taskId: active[0].id,
      agentId: active[0].agent_id,
      sessionId: active[0].session_id ?? null,
      taskState: active[0].state,
      activeTaskCount: active.length,
    };
  }
  if (f.last_owner) {
    return {
      kind: "recent_owner",
      taskId: f.last_owner.task,
      agentId: f.last_owner.agent_id,
      sessionId: sessionForTask(f, f.last_owner.task, f.last_owner.session_id),
      taskState: f.last_owner.state,
    };
  }
  return f.unowned ? { kind: "unowned" } : { kind: "idle" };
}

const isLiveFeature = (f: Pick<Feature, "state" | "single_truth">): boolean =>
  f.single_truth.kind !== "unverified_live_drift" &&
  (f.state === "live" || f.single_truth.kind === "live");

function spinePriorityRank(f: Feature, s: SpineWorkSignal): number {
  if (s.kind === "blocked") return 0;
  if (f.single_truth.kind === "unverified_live_drift") return 1;
  if (s.kind === "active_owner") return 2;
  if (s.kind === "active_tasks") return 3;
  if (f.state === "verified" || f.single_truth.kind === "verified") return 4;
  if (f.state === "implemented") return 5;
  return f.state === "planned" ? 6 : 7;
}

const isInFlightFeature = (f: Feature, s: SpineWorkSignal): boolean =>
  f.blocked !== null ||
  f.owner !== null ||
  s.kind === "active_tasks" ||
  f.single_truth.kind === "unverified_live_drift" ||
  f.single_truth.kind === "verified" ||
  f.state === "implemented" ||
  f.state === "verified";

interface RawSpineNeighbor {
  nextId: string;
  edgeKind: DependencyEdgeKind;
  viaFeatureId: string;
  label: string | null;
}

function directNeighbors(
  featureId: string,
  dir: "upstream" | "downstream",
  relIdx: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
): RawSpineNeighbor[] {
  const edges: RawSpineNeighbor[] = [];
  const out = relIdx.outgoing[featureId] ?? [];
  const inc = relIdx.incoming[featureId] ?? [];
  if (dir === "upstream") {
    for (const r of out)
      if (r.kind === "depends_on" && byId.has(r.target))
        edges.push({
          nextId: r.target,
          edgeKind: "depends_on",
          viaFeatureId: featureId,
          label: r.label,
        });
    for (const r of inc)
      if (r.kind === "blocks" && byId.has(r.source))
        edges.push({
          nextId: r.source,
          edgeKind: "blocked_by",
          viaFeatureId: featureId,
          label: r.label,
        });
  } else {
    for (const r of inc)
      if (r.kind === "depends_on" && byId.has(r.source))
        edges.push({
          nextId: r.source,
          edgeKind: "required_by",
          viaFeatureId: featureId,
          label: r.label,
        });
    for (const r of out)
      if (r.kind === "blocks" && byId.has(r.target))
        edges.push({
          nextId: r.target,
          edgeKind: "blocks",
          viaFeatureId: featureId,
          label: r.label,
        });
  }
  return edges.sort(
    (a, b) =>
      a.nextId.localeCompare(b.nextId) ||
      a.edgeKind.localeCompare(b.edgeKind) ||
      a.viaFeatureId.localeCompare(b.viaFeatureId),
  );
}

function countReachableCycleEdges(
  spineIds: readonly string[],
  dir: "upstream" | "downstream",
  relIdx: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
): number {
  const color = new Map<string, 1 | 2>();
  let backEdges = 0;
  const dfs = (id: string) => {
    color.set(id, 1);
    for (const e of directNeighbors(id, dir, relIdx, byId)) {
      const c = color.get(e.nextId);
      if (c === 1) backEdges += 1;
      else if (c === undefined) dfs(e.nextId);
    }
    color.set(id, 2);
  };
  for (const id of spineIds) if (color.get(id) === undefined) dfs(id);
  return backEdges;
}

function collectSpineDependencies(
  spineIds: readonly string[],
  dir: "upstream" | "downstream",
  relIdx: RelationIndex,
  byId: ReadonlyMap<string, Feature>,
  signals: ReadonlyMap<string, SpineWorkSignal>,
): { nodes: SpineDependencyNode[]; cycleGuardedEdges: number } {
  const spineSet = new Set(spineIds);
  const visitedDepth = new Map<string, number>();
  const linksById = new Map<string, SpineDependencyLink[]>();
  const queue = spineIds.map((id) => {
    visitedDepth.set(id, 0);
    return { id, depth: 0 };
  });

  for (let i = 0; i < queue.length; i += 1) {
    const { id: cur, depth } = queue[i];
    for (const e of directNeighbors(cur, dir, relIdx, byId)) {
      if (e.nextId === cur || spineSet.has(e.nextId)) continue;
      const nextDepth = depth + 1;
      const link: SpineDependencyLink = {
        viaFeatureId: e.viaFeatureId,
        edgeKind: e.edgeKind,
        label: e.label,
      };
      const prev = visitedDepth.get(e.nextId);
      if (prev !== undefined) {
        if (prev === nextDepth) {
          const arr = linksById.get(e.nextId) ?? [];
          if (
            !arr.some(
              (x) =>
                x.viaFeatureId === link.viaFeatureId &&
                x.edgeKind === link.edgeKind &&
                x.label === link.label,
            )
          ) {
            arr.push(link);
            linksById.set(e.nextId, arr);
          }
        }
        continue;
      }
      visitedDepth.set(e.nextId, nextDepth);
      linksById.set(e.nextId, [link]);
      queue.push({ id: e.nextId, depth: nextDepth });
    }
  }

  const nodes: SpineDependencyNode[] = [];
  for (const [id, depth] of visitedDepth) {
    if (spineSet.has(id) || depth <= 0) continue;
    const feature = byId.get(id);
    if (!feature) continue;
    const workSignal = signals.get(id) ?? deriveSpineWorkSignal(feature);
    nodes.push({
      feature,
      depth,
      proximity: depth === 1 ? "direct" : "transitive",
      links: linksById.get(id) ?? [],
      workSignal,
      sessionId: signalSessionId(workSignal),
    });
  }
  nodes.sort(
    (a, b) =>
      a.depth - b.depth ||
      spinePriorityRank(a.feature, a.workSignal) - spinePriorityRank(b.feature, b.workSignal) ||
      objectiveOrderKey(a.feature) - objectiveOrderKey(b.feature) ||
      a.feature.title.localeCompare(b.feature.title) ||
      a.feature.id.localeCompare(b.feature.id),
  );
  return { nodes, cycleGuardedEdges: countReachableCycleEdges(spineIds, dir, relIdx, byId) };
}

export function buildActiveSpineModel(
  mission: FeatureMission,
  relationIndex: RelationIndex,
  focusId: string | null = null,
): ActiveSpineModel {
  const byId = new Map(mission.features.map((f) => [f.id, f]));
  const totalFeatures = mission.features.length;
  const liveCount = mission.features.filter(isLiveFeature).length;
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

  const signals = new Map(mission.features.map((f) => [f.id, deriveSpineWorkSignal(f)]));
  const focused = focusId !== null ? (byId.get(focusId) ?? null) : null;
  let kind: "focused" | "active_work" | "all_live";
  let role: ActiveSpineNode["role"];
  let seeds: Feature[];

  if (focused) {
    kind = "focused";
    role = "focused";
    seeds = [focused];
  } else {
    const nonLive = mission.features.filter((f) => !isLiveFeature(f));
    if (nonLive.length === 0) {
      kind = "all_live";
      role = "live_reference";
      const leaves = mission.features.filter((f) => f.kind !== "domain");
      seeds = leaves.length ? leaves : mission.features;
    } else {
      kind = "active_work";
      const leaves = nonLive.filter((f) => f.kind !== "domain");
      const candidates = leaves.length ? leaves : nonLive;
      const inFlight = candidates.filter((f) => isInFlightFeature(f, signals.get(f.id)!));
      role = inFlight.length ? "in_flight" : "non_live";
      seeds = inFlight.length ? inFlight : candidates;
    }
  }

  const countUnique = (id: string, dir: "upstream" | "downstream") =>
    new Set(
      directNeighbors(id, dir, relationIndex, byId)
        .map((e) => e.nextId)
        .filter((n) => n !== id),
    ).size;

  const spine: ActiveSpineNode[] = seeds
    .map((feature) => {
      const workSignal = signals.get(feature.id)!;
      return {
        feature,
        role,
        workSignal,
        sessionId: signalSessionId(workSignal),
        directUpstreamCount: countUnique(feature.id, "upstream"),
        directDownstreamCount: countUnique(feature.id, "downstream"),
      };
    })
    .sort(
      (a, b) =>
        spinePriorityRank(a.feature, a.workSignal) - spinePriorityRank(b.feature, b.workSignal) ||
        b.directDownstreamCount - a.directDownstreamCount ||
        objectiveOrderKey(a.feature) - objectiveOrderKey(b.feature) ||
        a.feature.title.localeCompare(b.feature.title) ||
        a.feature.id.localeCompare(b.feature.id),
    );

  const spineIds = spine.map((n) => n.feature.id);
  const up = collectSpineDependencies(spineIds, "upstream", relationIndex, byId, signals);
  const down = collectSpineDependencies(spineIds, "downstream", relationIndex, byId, signals);
  const summary: ActiveSpineSummary = {
    totalFeatures,
    liveCount,
    nonLiveCount: totalFeatures - liveCount,
    spineCount: spine.length,
    upstreamCount: up.nodes.length,
    downstreamCount: down.nodes.length,
    directUpstreamCount: up.nodes.filter((n) => n.proximity === "direct").length,
    directDownstreamCount: down.nodes.filter((n) => n.proximity === "direct").length,
    cycleGuardedEdges: up.cycleGuardedEdges + down.cycleGuardedEdges,
  };

  if (kind === "focused" && focused) {
    return {
      kind,
      missionId: mission.id,
      focusId: focused.id,
      spine,
      upstream: up.nodes,
      downstream: down.nodes,
      summary,
    };
  }
  return {
    kind: kind === "all_live" ? "all_live" : "active_work",
    missionId: mission.id,
    focusId: null,
    spine,
    upstream: up.nodes,
    downstream: down.nodes,
    summary,
  };
}

const EDGE_LABELS: Record<DependencyEdgeKind, [zh: string, en: string]> = {
  depends_on: ["前置依赖", "prerequisite of"],
  blocked_by: ["阻塞", "blocks"],
  blocks: ["被其阻塞", "blocked by"],
  required_by: ["解锁自", "unlocked by"],
};

export const spineEdgeLabel = (kind: DependencyEdgeKind, locale: FeatureLocale): string =>
  EDGE_LABELS[kind][locale === "zh" ? 0 : 1];

export function spineLinkText(
  link: SpineDependencyLink,
  featuresById: ReadonlyMap<string, Pick<Feature, "title" | "title_zh">>,
  locale: FeatureLocale,
) {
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

const BLOCKER_KIND: Record<string, [zh: string, en: string]> = {
  mission_halted: ["任务阻断", "mission halted"],
  mission_paused: ["任务暂停", "mission paused"],
  main_red: ["主干变红", "main is red"],
  sent_back: ["已打回", "sent back"],
  cancelled: ["已取消", "cancelled"],
  accepted_without_landing: ["未经门禁验收", "accepted outside a gate"],
};

export function spineWorkSignalText(signal: SpineWorkSignal, locale: FeatureLocale): string {
  const zh = locale === "zh";
  const task = (id: number | null, prefix: string) => (id === null ? "" : ` · ${prefix}${id}`);
  switch (signal.kind) {
    case "blocked": {
      const lbl = BLOCKER_KIND[signal.blockerKind]?.[zh ? 0 : 1] ?? signal.blockerKind;
      return zh
        ? `已阻塞（${lbl}）${signal.reason ? `：${signal.reason}` : ""}`
        : `blocked (${lbl})${signal.reason ? `: ${signal.reason}` : ""}`;
    }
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

const STATE_ZH_LABEL: Record<FeatureState, string> = {
  planned: "规划中",
  implemented: "已实现",
  verified: "已验证",
  live: "已上线",
};

export function mindMapNodeTitle(
  node: Pick<MindMapTreeNode, "nodeKind" | "title" | "feature" | "clusterState">,
  locale: FeatureLocale,
  missionHeading?: string,
): string {
  if (node.feature)
    return locale === "zh" && node.feature.title_zh ? node.feature.title_zh : node.feature.title;
  if (node.nodeKind === "mission") return firstLine(missionHeading ?? "") || node.title;
  if (node.clusterState)
    return locale === "zh"
      ? STATE_ZH_LABEL[node.clusterState]
      : STATE_INFO[node.clusterState].label;
  if (locale !== "zh") return node.title;
  if (node.title === "General Capabilities") return "通用能力";
  const range = /^Objectives? (.+)$/.exec(node.title);
  if (range) return `目标 ${range[1]}`;
  const group = /^Group (.+)$/.exec(node.title);
  return group ? `分组 ${group[1]}` : node.title;
}
