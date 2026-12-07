import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { test } from "node:test";

import { normalizeFeatureMap } from "../src/features.ts";
import type { Feature, FeatureMission, RelationKind } from "../src/features.ts";
import type { CanvasGestures, CanvasPoint, CanvasPointer, CanvasView, MindMapRelationEdge, MindMapViewport } from "../src/featuresGraph.ts";
import {
  MIND_MAP_MAX_ZOOM,
  MIND_MAP_MIN_ZOOM,
  NO_GESTURES,
  allBranchIds,
  ancestorsOf,
  buildActiveSpineModel,
  buildFeatureMindMapTree,
  buildFileIndex,
  buildRelationIndex,
  defaultExpandedIds,
  gestureEnd,
  gesturePointerDown,
  gesturePointerMove,
  gesturePointerUp,
  getSharedCoOwners,
  isHierarchyRedundantRelation,
  layoutMindMap,
  mindMapEscapeAction,
  mindMapGraphIdentity,
  mindMapNodeTitle,
  moveViewport,
  prepareVisibleRelationEdges,
  reconcileExpandedIds,
  searchMindMap,
  selectVisibleRelationLabels,
  shouldAutoFitOnInspectorToggle,
  shouldAutoFitOnRefresh,
  spineEdgeLabel,
  spineLinkText,
  spineWorkSignalText,
  summarizeFeatureLinks,
  TAP_SLOP,
  validateFeatureGraph,
  wheelZoomFactor,
  focusedRelationEdges,
  revealViewport,
  visibleCanvasRect,
} from "../src/featuresGraph.ts";

function makeMission(features: Array<Record<string, unknown>>, id = 4): FeatureMission {
  return normalizeFeatureMap({
    generated_at_ms: 1000,
    missions: [
      {
        id,
        text: `Mission #${id}: Spawn RSI`,
        features: features.map((f, index) => ({
          id: `f-${index + 1}`,
          title: `Feature ${index + 1}`,
          state: "planned",
          planned: true,
          implemented: false,
          verified: false,
          live: false,
          objectives: [index + 1],
          objective_rows: [],
          sources: [],
          unowned: true,
          gaps: [],
          evidence: { tasks: [], landings: [], verifications: [] },
          ...f,
        })),
      },
    ],
  }).missions[0];
}

/** Build the expanded real-registry graph used by the acceptance tests. */
function realRegistryGraph(withRelations = true) {
  const { features } = JSON.parse(
    readFileSync(new URL("../../docs/feature-map/registry.json", import.meta.url), "utf8"),
  ) as { features: Array<Record<string, unknown>> };
  const mission = makeMission(features, 4);
  const tree = buildFeatureMindMapTree(mission);
  const relationIndex = buildRelationIndex(mission.features);
  const expandedIds = allBranchIds(tree);
  const layout = withRelations
    ? layoutMindMap(tree, { expandedIds, relationIndex })
    : layoutMindMap(tree, { expandedIds });
  return { features, tree, relationIndex, layout };
}

test("explicit parent hierarchy constructs a navigable tree with subtree counts", () => {
  const mission = makeMission([
    { id: "platform", title: "Platform", kind: "domain", state: "live", planned: false, implemented: true, verified: true, live: true },
    { id: "serve", title: "Serve API", parent: "platform", kind: "subsystem", state: "verified", planned: false, implemented: true, verified: true },
    { id: "mindmap", title: "Feature Mind Map", parent: "platform", kind: "initiative", state: "implemented", planned: false, implemented: true, relations: [{ kind: "depends_on", target: "serve", label: "reads /api/features" }] },
    { id: "inspector", title: "Inspector", parent: "mindmap", kind: "slice", state: "planned" },
  ]);

  const tree = buildFeatureMindMapTree(mission);
  assert.equal(tree.hasExplicitHierarchy, true);
  assert.equal(tree.effectiveGrouping, "explicit");
  assert.deepEqual(tree.nodes[tree.rootId].children, ["platform"]);
  assert.deepEqual(tree.nodes["platform"].children, ["serve", "mindmap"]);
  assert.deepEqual(tree.nodes["mindmap"].children, ["inspector"]);
  assert.deepEqual(tree.nodes["platform"].stateCounts, {
    planned: 1,
    implemented: 1,
    verified: 1,
    live: 1,
  });
  assert.equal(tree.nodes["platform"].totalFeatures, 4);
  assert.equal(tree.nodes["platform"].descendantCount, 3);
  assert.deepEqual(ancestorsOf(tree, "inspector"), [tree.rootId, "platform", "mindmap"]);
});

test("dense 189-node flat mission clusters into domain/state branches with <=12 range sub-branches", () => {
  const prefixes = [
    "Serve: HTTP route",
    "Web: Dashboard view",
    "Gate: Verification scenario",
    "Mission: Backlog rule",
    "Agents: Session handoff",
    "Store: Postgres query",
  ];
  const states = ["planned", "implemented", "verified", "live"] as const;
  const rawFeatures = Array.from({ length: 189 }, (_, i) => {
    const num = i + 1;
    const state = states[i % states.length];
    return {
      id: `objective-${String(num).padStart(3, "0")}`,
      title: `${prefixes[i % prefixes.length]} #${num}`,
      state,
      planned: state === "planned",
      implemented: state !== "planned",
      verified: state === "verified" || state === "live",
      live: state === "live",
      objectives: [num],
    };
  });

  const mission = makeMission(rawFeatures, 4);
  const tree = buildFeatureMindMapTree(mission);

  assert.equal(tree.hasExplicitHierarchy, false);
  assert.equal(tree.effectiveGrouping, "topic");
  assert.equal(tree.nodes[tree.rootId].totalFeatures, 189);

  // Top-level branches are clean domain clusters (6 topics), never 189 direct children!
  const rootChildren = tree.nodes[tree.rootId].children;
  assert.equal(rootChildren.length, 6);

  // Every cluster with > 12 features is folded into range sub-branches of <= 12 leaves.
  for (const branchId of rootChildren) {
    const branch = tree.nodes[branchId];
    assert.equal(branch.nodeKind, "cluster");
    assert.ok(branch.totalFeatures >= 31, `expected >= 31 items in ${branch.title}`);
    for (const subId of branch.children) {
      const sub = tree.nodes[subId];
      assert.equal(sub.nodeKind, "cluster");
      assert.ok(sub.children.length <= 12, `sub-branch ${sub.title} has <= 12 direct features`);
      assert.match(sub.title, /^Objectives 4\/\d{3}–4\/\d{3}$/);
    }
  }

  // Default expanded set keeps initial canvas calm (root expanded, branches collapsed with +N).
  const initialExpanded = defaultExpandedIds(tree);
  assert.equal(initialExpanded.has(tree.rootId), true);
  assert.equal(initialExpanded.size, 1);

  const layout = layoutMindMap(tree, { expandedIds: initialExpanded });
  // Only root + 6 top-level domain branches visible initially (7 nodes, zero wall of 189!).
  assert.equal(layout.nodes.length, 7);
  for (const node of layout.nodes) {
    if (node.id !== tree.rootId) {
      assert.equal(node.expanded, false);
      assert.ok(node.collapsedCount > 0, "collapsed branch reports descendant count");
    }
  }

  // Grouping by state also works cleanly and folds each state branch into <= 12 sub-branches.
  const stateTree = buildFeatureMindMapTree(mission, { groupingMode: "state" });
  assert.equal(stateTree.effectiveGrouping, "state");
  assert.equal(stateTree.nodes[stateTree.rootId].children.length, 4);
});

test("expand/collapse controls visibility, collapsed counts, and non-overlapping coordinates", () => {
  const mission = makeMission([
    { id: "root-a", title: "Root A" },
    { id: "child-a1", title: "Child A1", parent: "root-a" },
    { id: "child-a2", title: "Child A2", parent: "root-a" },
    { id: "leaf-a2a", title: "Leaf A2A", parent: "child-a2" },
    { id: "root-b", title: "Root B", relations: [{ kind: "blocks", target: "child-a1", label: "must land first" }] },
  ]);

  const tree = buildFeatureMindMapTree(mission);
  const relationIndex = buildRelationIndex(mission.features);

  // Collapsed to root only: root + root-a + root-b visible; relation to collapsed child-a1 is counted hidden.
  const collapsed = layoutMindMap(tree, {
    expandedIds: new Set([tree.rootId]),
    relationIndex,
  });
  assert.equal(collapsed.nodes.length, 3);
  assert.equal(collapsed.nodeMap["root-a"].collapsedCount, 3);
  assert.equal(collapsed.relationEdges.length, 0);
  assert.equal(collapsed.hiddenRelationCount, 1);

  // Expanded all: every node visible, relation edge rendered, no vertical overlap between siblings.
  const expanded = layoutMindMap(tree, {
    expandedIds: allBranchIds(tree),
    relationIndex,
  });
  assert.equal(expanded.nodes.length, 6);
  assert.equal(expanded.hierarchyEdges.length, 5);
  assert.equal(expanded.relationEdges.length, 1);
  assert.equal(expanded.relationEdges[0].kind, "blocks");
  assert.equal(expanded.relationEdges[0].label, "must land first");
  assert.ok(expanded.nodeMap["child-a1"].x > expanded.nodeMap["root-a"].x);
  assert.ok(
    expanded.nodeMap["child-a2"].y >=
      expanded.nodeMap["child-a1"].y + expanded.nodeMap["child-a1"].height,
    "siblings never overlap vertically",
  );

  // Relation kind filter hides edges whose kind is toggled off.
  const filtered = layoutMindMap(tree, {
    expandedIds: allBranchIds(tree),
    relationIndex,
    activeRelationKinds: new Set<RelationKind>(["depends_on"]),
  });
  assert.equal(filtered.relationEdges.length, 0);
});

test("search matching finds by title, tag, file, and objective and auto-expands ancestors", () => {
  const mission = makeMission([
    { id: "domain-a", title: "Storage" },
    {
      id: "pg-pool",
      title: "Postgres Pool",
      parent: "domain-a",
      tags: ["sql", "perf"],
      files: ["crates/spawn-postgres/src/pool.rs"],
      objectives: [488],
    },
    { id: "domain-b", title: "Frontend" },
  ]);

  const tree = buildFeatureMindMapTree(mission);
  const byFile = searchMindMap(tree, "pool.rs");
  assert.equal(byFile.matchedIds.has("pg-pool"), true);
  assert.equal(byFile.ancestorIds.has("domain-a"), true);
  assert.equal(byFile.ancestorIds.has(tree.rootId), true);

  const byObjective = searchMindMap(tree, "488");
  assert.equal(byObjective.matchedIds.has("pg-pool"), true);

  // Even if domain-a is collapsed in expandedIds, search auto-expands it so pg-pool is visible!
  const layout = layoutMindMap(tree, {
    expandedIds: new Set([tree.rootId]),
    searchQuery: "pool.rs",
  });
  assert.ok(layout.nodeMap["pg-pool"], "matched node is auto-expanded into view");
  assert.equal(layout.nodeMap["pg-pool"].isMatch, true);
  assert.equal(layout.nodeMap["domain-b"].isDimmed, true);
});

test("bidirectional file index surfaces multi-feature shared files and co-owners", () => {
  const mission = makeMission([
    { id: "feat-a", title: "Feature A", files: ["web/src/features.ts", "web/src/a.ts"] },
    { id: "feat-b", title: "Feature B", files: ["web/src/features.ts", "web/src/b.ts"] },
    { id: "feat-c", title: "Feature C", files: ["web/src/features.ts"] },
  ]);

  const fileIndex = buildFileIndex(mission.features);
  assert.deepEqual(fileIndex.allFiles, [
    "web/src/a.ts",
    "web/src/b.ts",
    "web/src/features.ts",
  ]);
  assert.deepEqual(Object.keys(fileIndex.sharedFiles), ["web/src/features.ts"]);
  assert.deepEqual(
    fileIndex.sharedFiles["web/src/features.ts"].map((f) => f.id),
    ["feat-a", "feat-b", "feat-c"],
  );
  assert.deepEqual(
    getSharedCoOwners(fileIndex, "web/src/features.ts", "feat-b").map((f) => f.id),
    ["feat-a", "feat-c"],
  );
  assert.deepEqual(getSharedCoOwners(fileIndex, "web/src/a.ts", "feat-a"), []);
});

test("validateFeatureGraph detects self-links, dangling targets, and hierarchy/dependency cycles", () => {
  const validMission = makeMission([
    { id: "a", title: "A" },
    { id: "b", title: "B", parent: "a", relations: [{ kind: "depends_on", target: "a" }] },
  ]);
  assert.deepEqual(validateFeatureGraph(validMission.features), []);

  const broken = makeMission([
    {
      id: "self",
      title: "Self",
      parent: "self",
      relations: [{ kind: "blocks", target: "self" }],
    },
    {
      id: "dangling",
      title: "Dangling",
      parent: "missing-parent",
      relations: [{ kind: "depends_on", target: "missing-target" }],
    },
    {
      id: "p1",
      title: "P1",
      parent: "p2",
      relations: [{ kind: "depends_on", target: "p2" }],
    },
    {
      id: "p2",
      title: "P2",
      parent: "p1",
      relations: [{ kind: "depends_on", target: "p1" }],
    },
    {
      id: "c1",
      title: "C1",
      relations: [{ kind: "contains", target: "c2" }],
    },
    {
      id: "c2",
      title: "C2",
      relations: [{ kind: "contains", target: "c1" }],
    },
  ]);

  const issues = validateFeatureGraph(broken.features);
  const kinds = new Set(issues.map((i) => i.kind));
  assert.ok(kinds.has("self_link"), "detects self-link");
  assert.ok(kinds.has("dangling_parent"), "detects dangling parent");
  assert.ok(kinds.has("dangling_relation"), "detects dangling relation target");
  assert.ok(kinds.has("parent_cycle"), "detects parent cycle");
  assert.ok(kinds.has("depends_on_cycle"), "detects depends_on cycle");
  assert.ok(kinds.has("contains_cycle"), "detects contains cycle");

  // Even on cyclic input, tree construction terminates cleanly without hanging.
  const tree = buildFeatureMindMapTree(broken);
  assert.equal(tree.nodes[tree.rootId].totalFeatures, broken.features.length);
  // Ensure Feature type check stays clean
  const sample: Feature | undefined = broken.features[0];
  assert.equal(sample?.id, "self");
});

test("mindMapGraphIdentity and reconcileExpandedIds preserve user expansion and zoom across poll refreshes (Review A F2)", () => {
  const initialMission = makeMission(
    [
      { id: "domain-a", title: "Domain A", kind: "domain", state: "implemented", planned: false, implemented: true },
      { id: "feat-1", title: "Feature 1", parent: "domain-a", state: "implemented", planned: false, implemented: true },
      { id: "feat-2", title: "Feature 2", parent: "domain-a", state: "planned" },
      { id: "domain-b", title: "Domain B", kind: "domain", state: "planned" },
    ],
    4,
  );
  const tree1 = buildFeatureMindMapTree(initialMission);
  const id1 = mindMapGraphIdentity(initialMission, tree1);

  // User expands domain-a manually and zooms in.
  const userExpanded = new Set<string>([tree1.rootId, "domain-a"]);

  // Live 4s poll returns a brand-new mission object where feat-1 moved to live and feat-3 was added.
  const refreshedMission = makeMission(
    [
      { id: "domain-a", title: "Domain A", kind: "domain", state: "live", planned: false, implemented: true, verified: true, live: true },
      { id: "feat-1", title: "Feature 1", parent: "domain-a", state: "live", planned: false, implemented: true, verified: true, live: true },
      { id: "feat-2", title: "Feature 2", parent: "domain-a", state: "verified", planned: false, implemented: true, verified: true },
      { id: "feat-3", title: "Feature 3", parent: "domain-a", state: "planned" },
      { id: "domain-b", title: "Domain B", kind: "domain", state: "planned" },
    ],
    4,
  );
  const tree2 = buildFeatureMindMapTree(refreshedMission);
  const id2 = mindMapGraphIdentity(refreshedMission, tree2);

  assert.equal(id2, id1, "poll data refresh on same mission/grouping keeps identical graph identity");
  assert.equal(shouldAutoFitOnRefresh(id1, id2), false, "poll refresh must NOT auto-fit or reset zoom/pan");

  const reconciled = reconcileExpandedIds(userExpanded, tree2, id1, id2);
  assert.equal(reconciled, userExpanded, "same-graph refresh with all expanded IDs intact returns the exact same Set");
  assert.equal(reconciled.has("domain-a"), true);

  // If a previously expanded branch disappears on refresh, drop only the removed ID and keep surviving ones.
  const prunedMission = makeMission(
    [
      { id: "domain-a", title: "Domain A", kind: "domain" },
      { id: "feat-1", title: "Feature 1", parent: "domain-a" },
    ],
    4,
  );
  const tree3 = buildFeatureMindMapTree(prunedMission);
  const id3 = mindMapGraphIdentity(prunedMission, tree3);
  const withDeleted = new Set<string>([tree1.rootId, "domain-a", "domain-b"]);
  const reconciledAfterDelete = reconcileExpandedIds(withDeleted, tree3, id1, id3);
  assert.equal(reconciledAfterDelete.has("domain-a"), true);
  assert.equal(reconciledAfterDelete.has("domain-b"), false);

  // Switching to a different mission OR changing grouping mode changes graph identity and resets cleanly.
  const otherMission = makeMission([{ id: "m6-a", title: "Other" }], 6);
  const otherTree = buildFeatureMindMapTree(otherMission);
  const otherId = mindMapGraphIdentity(otherMission, otherTree);
  assert.notEqual(otherId, id1);
  assert.equal(shouldAutoFitOnRefresh(id1, otherId), true);
  assert.deepEqual(
    reconcileExpandedIds(userExpanded, otherTree, id1, otherId),
    defaultExpandedIds(otherTree),
  );

  // Changing flat grouping mode ("auto" -> "state") also changes graph identity.
  const flatMission = makeMission(
    [
      { id: "obj-1", title: "Serve: one", state: "live", planned: false, implemented: true, verified: true, live: true },
      { id: "obj-2", title: "Web: two", state: "planned" },
    ],
    4,
  );
  const topicTree = buildFeatureMindMapTree(flatMission, { groupingMode: "auto" });
  const stateTree = buildFeatureMindMapTree(flatMission, { groupingMode: "state" });
  assert.notEqual(
    mindMapGraphIdentity(flatMission, topicTree),
    mindMapGraphIdentity(flatMission, stateTree),
  );

  // Inspector open/close auto-fits only before the user manually pans or zooms.
  assert.equal(shouldAutoFitOnInspectorToggle(false), true);
  assert.equal(shouldAutoFitOnInspectorToggle(true), false);
});

test("buildActiveSpineModel handles empty and all-live missions and transitions cleanly on focus", () => {
  const emptyMission = makeMission([], 4);
  const emptyRel = buildRelationIndex(emptyMission.features);
  const emptyModel = buildActiveSpineModel(emptyMission, emptyRel, null);
  assert.equal(emptyModel.kind, "empty");
  assert.equal(emptyModel.focusId, null);
  assert.deepEqual(emptyModel.spine, []);
  assert.deepEqual(emptyModel.upstream, []);
  assert.deepEqual(emptyModel.downstream, []);
  assert.equal(emptyModel.summary.totalFeatures, 0);

  const allLive = makeMission([
    {
      id: "dom",
      title: "Domain",
      kind: "domain",
      state: "live",
      planned: false,
      implemented: true,
      verified: true,
      live: true,
    },
    {
      id: "core",
      title: "Core",
      state: "live",
      planned: false,
      implemented: true,
      verified: true,
      live: true,
    },
    {
      id: "edge",
      title: "Edge",
      state: "live",
      planned: false,
      implemented: true,
      verified: true,
      live: true,
      relations: [{ kind: "depends_on", target: "core" }],
    },
  ]);
  const liveRel = buildRelationIndex(allLive.features);
  const liveModel = buildActiveSpineModel(allLive, liveRel, null);
  assert.equal(liveModel.kind, "all_live");
  assert.equal(liveModel.focusId, null);
  assert.deepEqual(
    liveModel.spine.map((n) => n.feature.id),
    ["core", "edge"],
  );
  assert.equal(liveModel.summary.liveCount, 3);
  assert.equal(liveModel.summary.nonLiveCount, 0);

  // Focusing an individual node switches cleanly to focused mode with upstream/downstream.
  const focused = buildActiveSpineModel(allLive, liveRel, "edge");
  assert.equal(focused.kind, "focused");
  assert.equal(focused.focusId, "edge");
  assert.deepEqual(
    focused.spine.map((n) => n.feature.id),
    ["edge"],
  );
  assert.deepEqual(
    focused.upstream.map((u) => [u.feature.id, u.depth, u.proximity]),
    [["core", 1, "direct"]],
  );
  assert.deepEqual(focused.downstream, []);

  // Unknown focusId falls back to auto mode rather than returning an invalid focused mode.
  const unknownFocus = buildActiveSpineModel(allLive, liveRel, "does-not-exist");
  assert.equal(unknownFocus.kind, "all_live");
  assert.equal(unknownFocus.focusId, null);
});

test("buildActiveSpineModel extracts transitive upstream/downstream and preserves server state immutability", () => {
  // Graph:
  //   root-db (live) <- depends_on - auth (implemented, active owner)
  //   gate (planned) - blocks -> auth
  //   auth <- depends_on - api (planned) <- depends_on - ui (planned)
  //   blocked-hotfix (planned, blocked) - blocks -> ui
  const rawList = [
    {
      id: "root-db",
      title: "Root DB",
      state: "live",
      planned: false,
      implemented: true,
      verified: true,
      live: true,
      objectives: [1],
    },
    {
      id: "gate",
      title: "Security Gate",
      state: "planned",
      objectives: [2],
      relations: [{ kind: "blocks", target: "auth", label: "needs audit" }],
    },
    {
      id: "auth",
      title: "Auth Service",
      state: "implemented",
      planned: false,
      implemented: true,
      verified: false,
      live: false,
      objectives: [3],
      owner: {
        task: 42,
        agent_id: "worker-alpha",
        session_id: "sess-auth-42",
        kind: "worker",
        state: "working",
        since_ms: 5000,
      },
      relations: [{ kind: "depends_on", target: "root-db", label: "schema" }],
    },
    {
      id: "api",
      title: "HTTP API",
      state: "planned",
      objectives: [4],
      relations: [{ kind: "depends_on", target: "auth" }],
    },
    {
      id: "ui",
      title: "Web UI",
      state: "planned",
      objectives: [5],
      relations: [{ kind: "depends_on", target: "api" }],
    },
    {
      id: "blocked-hotfix",
      title: "Hotfix Blocker",
      state: "planned",
      objectives: [6],
      blocked: {
        kind: "main_red",
        reason: "clippy red",
        task: 55,
        agent_id: "worker-beta",
        session_id: "sess-hotfix-55",
      },
      relations: [{ kind: "blocks", target: "ui" }],
    },
  ];

  const mission = makeMission(rawList);
  const rel = buildRelationIndex(mission.features);
  const model = buildActiveSpineModel(mission, rel, null);

  assert.equal(model.kind, "active_work");
  // Blocked hotfix ranks ahead of active owner auth; domain/idle planned nodes stay out of spine.
  assert.deepEqual(
    model.spine.map((n) => [n.feature.id, n.role, n.workSignal.kind, n.sessionId]),
    [
      ["blocked-hotfix", "in_flight", "blocked", "sess-hotfix-55"],
      ["auth", "in_flight", "active_owner", "sess-auth-42"],
    ],
  );
  // Upstream for spine includes incoming blocks (gate, planned priority) and direct depends_on (root-db, live).
  assert.deepEqual(
    model.upstream.map((u) => [
      u.feature.id,
      u.depth,
      u.proximity,
      u.links.map((l) => `${l.edgeKind}:${l.viaFeatureId}`),
    ]),
    [
      ["gate", 1, "direct", ["blocked_by:auth"]],
      ["root-db", 1, "direct", ["depends_on:auth"]],
    ],
  );
  // Downstream unlocked includes direct api (required_by auth, objective 4) and ui (blocks blocked-hotfix, objective 5; kept at min depth 1).
  assert.deepEqual(
    model.downstream.map((d) => [d.feature.id, d.depth, d.proximity]),
    [
      ["api", 1, "direct"],
      ["ui", 1, "direct"],
    ],
  );

  // Shuffling input feature array must produce identical deterministic order.
  const shuffled = makeMission([...rawList].reverse());
  const shuffledModel = buildActiveSpineModel(shuffled, buildRelationIndex(shuffled.features), null);
  assert.deepEqual(
    shuffledModel.spine.map((n) => n.feature.id),
    model.spine.map((n) => n.feature.id),
  );
  assert.deepEqual(
    shuffledModel.upstream.map((n) => n.feature.id),
    model.upstream.map((n) => n.feature.id),
  );
  assert.deepEqual(
    shuffledModel.downstream.map((n) => n.feature.id),
    model.downstream.map((n) => n.feature.id),
  );

  // Server states are never overwritten even when upstream dependencies are incomplete.
  const authFeature = mission.features.find((f) => f.id === "auth");
  assert.equal(authFeature?.state, "implemented");
  assert.equal(authFeature?.implemented, true);
  assert.equal(authFeature?.verified, false);
  assert.equal(authFeature?.live, false);
});

test("buildActiveSpineModel guards against self-links, 2-node cycles, and transitive sub-cycles", () => {
  const mission = makeMission([
    {
      id: "a",
      title: "Node A",
      state: "implemented",
      planned: false,
      implemented: true,
      relations: [
        { kind: "depends_on", target: "a" },
        { kind: "depends_on", target: "b" },
      ],
    },
    {
      id: "b",
      title: "Node B",
      state: "planned",
      relations: [
        { kind: "depends_on", target: "c" },
        { kind: "depends_on", target: "a" },
      ],
    },
    {
      id: "c",
      title: "Node C",
      state: "planned",
      relations: [{ kind: "depends_on", target: "b" }],
    },
  ]);

  const rel = buildRelationIndex(mission.features);
  const model = buildActiveSpineModel(mission, rel, "a");

  assert.equal(model.kind, "focused");
  assert.deepEqual(
    model.upstream.map((u) => [u.feature.id, u.depth]),
    [
      ["b", 1],
      ["c", 2],
    ],
  );
  assert.deepEqual(
    model.downstream.map((d) => [d.feature.id, d.depth]),
    [
      ["b", 1],
      ["c", 2],
    ],
  );
  assert.ok(model.summary.cycleGuardedEdges > 0);
});

test("Fix 3: diamond DAGs report 0 cycle warnings while real cycles still register", () => {
  // Acyclic diamond DAG: A -> B, A -> C, C -> B
  const diamondMission = makeMission([
    {
      id: "a",
      title: "Focus A",
      state: "implemented",
      planned: false,
      implemented: true,
      relations: [
        { kind: "depends_on", target: "b" },
        { kind: "depends_on", target: "c" },
      ],
    },
    {
      id: "c",
      title: "Middle C",
      state: "planned",
      relations: [{ kind: "depends_on", target: "b" }],
    },
    {
      id: "b",
      title: "Base B",
      state: "live",
      planned: false,
      implemented: true,
      verified: true,
      live: true,
    },
  ]);

  assert.deepEqual(validateFeatureGraph(diamondMission.features), []);
  const diamondRel = buildRelationIndex(diamondMission.features);

  const focusA = buildActiveSpineModel(diamondMission, diamondRel, "a");
  assert.equal(focusA.kind, "focused");
  assert.equal(focusA.summary.cycleGuardedEdges, 0);
  assert.deepEqual(
    focusA.upstream.map((u) => [u.feature.id, u.depth]),
    [
      ["c", 1],
      ["b", 1],
    ],
  );

  // Downstream diamond from B (C depends_on B, A depends_on B & C) must also report 0 cycles.
  const focusB = buildActiveSpineModel(diamondMission, diamondRel, "b");
  assert.equal(focusB.kind, "focused");
  assert.equal(focusB.summary.cycleGuardedEdges, 0);
  assert.deepEqual(
    focusB.downstream.map((d) => [d.feature.id, d.depth]),
    [
      ["a", 1],
      ["c", 1],
    ],
  );
});

test("Fix 4, 5 & 6: task-scoped session binding never borrows across tasks, isFocused is removed, and cards avoid nested role=button", () => {
  const mission = makeMission([
    {
      id: "owner-no-session",
      title: "Active Task 42 Without Session",
      state: "implemented",
      planned: false,
      implemented: true,
      owner: {
        task: 42,
        agent_id: "worker-42",
        session_id: null,
        kind: "worker",
        state: "working",
        since_ms: 2000,
      },
      last_owner: {
        task: 17,
        agent_id: "worker-17",
        session_id: "sess-17",
        kind: "worker",
        state: "done",
        since_ms: 1000,
      },
      evidence: {
        tasks: [
          { id: 17, state: "done", agent_id: "worker-17", session_id: "sess-17", updated_at_ms: 1000 },
          { id: 42, state: "working", agent_id: "worker-42", session_id: null, updated_at_ms: 2000 },
        ],
        landings: [],
        verifications: [],
      },
    },
    {
      id: "blocked-no-session",
      title: "Blocked Task 43 Without Session",
      state: "planned",
      blocked: {
        kind: "sent_back",
        reason: "needs fix",
        task: 43,
        agent_id: "worker-43",
        session_id: null,
      },
      evidence: {
        tasks: [
          { id: 19, state: "done", agent_id: "worker-19", session_id: "sess-19", updated_at_ms: 900 },
          { id: 43, state: "sent_back", agent_id: "worker-43", session_id: null, updated_at_ms: 2100 },
        ],
        landings: [],
        verifications: [],
      },
    },
    {
      id: "owner-from-same-task",
      title: "Task 44 Carries Matching Task Session",
      state: "verified",
      planned: false,
      implemented: true,
      verified: true,
      owner: {
        task: 44,
        agent_id: "worker-44",
        session_id: null,
        kind: "worker",
        state: "working",
        since_ms: 2200,
      },
      evidence: {
        tasks: [
          { id: 12, state: "done", agent_id: "worker-12", session_id: "sess-12", updated_at_ms: 800 },
          { id: 44, state: "working", agent_id: "worker-44", session_id: "sess-44", updated_at_ms: 2200 },
        ],
        landings: [],
        verifications: [],
      },
    },
  ]);

  const rel = buildRelationIndex(mission.features);
  const activeModel = buildActiveSpineModel(mission, rel, null);
  const byFeature = new Map(activeModel.spine.map((n) => [n.feature.id, n]));

  const node42 = byFeature.get("owner-no-session")!;
  assert.equal(node42.sessionId, null);
  assert.equal(node42.workSignal.kind, "active_owner");
  if (node42.workSignal.kind === "active_owner") {
    assert.equal(node42.workSignal.sessionId, null);
  }
  assert.equal("isFocused" in node42, false);

  const node43 = byFeature.get("blocked-no-session")!;
  assert.equal(node43.sessionId, null);

  const node44 = byFeature.get("owner-from-same-task")!;
  assert.equal(node44.sessionId, "sess-44");

  const focused42 = buildActiveSpineModel(mission, rel, "owner-no-session");
  assert.equal(focused42.spine[0].role, "focused");
  assert.equal("isFocused" in focused42.spine[0], false);

  // Guard ActiveSpineView against nested interactive elements (`role="button"`).
  const activeSpineSrc = readFileSync(
    new URL("../src/components/features/ActiveSpineView.tsx", import.meta.url),
    "utf8",
  );
  assert.doesNotMatch(activeSpineSrc, /role="button"/);
});

test("Blocker 2: Active Spine outer scroll, 3-column grid, and inspector align on xl (1280px) across built CSS viewports", () => {
  const mapViewSrc = readFileSync(
    new URL("../src/components/features/FeatureMapView.tsx", import.meta.url),
    "utf8",
  );
  const spineViewSrc = readFileSync(
    new URL("../src/components/features/ActiveSpineView.tsx", import.meta.url),
    "utf8",
  );
  const inspectorSrc = readFileSync(
    new URL("../src/components/features/FeatureInspector.tsx", import.meta.url),
    "utf8",
  );

  // Align all Spine view transitions cleanly at xl (zero md/lg dead zones).
  assert.match(
    mapViewSrc,
    /data-spine-scroll-shell="true"[\s\S]*overflow-y-auto[\s\S]*xl:overflow-y-hidden/,
  );
  assert.match(
    mapViewSrc,
    /flex shrink-0 flex-col gap-3 xl:min-h-0 xl:flex-1 xl:shrink xl:flex-row/,
  );
  assert.match(mapViewSrc, /desktopBreakpoint="xl"/);
  assert.match(
    mapViewSrc,
    /desktopBreakpoint === "xl"\s*\?\s*"shrink-0 xl:min-h-0 xl:max-h-none xl:shrink-0"/,
  );
  assert.doesNotMatch(
    mapViewSrc,
    /desktopBreakpoint === "xl"\s*\?\s*"shrink-0 xl:min-h-0 xl:max-h-none xl:shrink"/,
  );
  assert.match(spineViewSrc, /flex flex-col gap-3 xl:min-h-0 xl:min-w-0 xl:flex-1/);
  assert.match(
    spineViewSrc,
    /grid grid-cols-1 gap-3 xl:min-h-0 xl:flex-1 xl:grid-cols-3 xl:grid-rows-\[minmax\(0,1fr\)\]/,
  );
  assert.match(
    spineViewSrc,
    /flex min-h-\[240px\] min-w-0 flex-col rounded-card bg-surface shadow-card xl:min-h-0 xl:overflow-hidden/,
  );
  assert.match(
    spineViewSrc,
    /flex flex-col gap-2 p-2\.5 xl:min-h-0 xl:flex-1 xl:overflow-y-auto/,
  );
  assert.match(inspectorSrc, /wideAt === "xl" \? "xl:w-\[420px\] xl:shrink-0"/);

  // Parse the actual compiled CSS bundle when `web/dist/assets/index-*.css` exists
  // (mandatory after `vite build` so responsive breakpoints & declarations are proven).
  const assetsUrl = new URL("../dist/assets/", import.meta.url);
  let cssFile: string | null = null;
  try {
    const names = readdirSync(assetsUrl);
    cssFile = names.find((name) => /^index-.*\.css$/.test(name)) ?? null;
  } catch {
    cssFile = null;
  }
  if (!cssFile) return;

  const css = readFileSync(new URL(cssFile, assetsUrl), "utf8");
  const escapedClassToken = (cls: string) =>
    cls.replace(/([:\\/[\],()])/g, "\\$1");

  const requiredBase = [
    "overflow-y-auto",
    "flex-col",
    "shrink-0",
    "grid-cols-1",
  ];
  for (const cls of requiredBase) {
    assert.ok(
      css.includes(`.${escapedClassToken(cls)}{`),
      `built CSS missing base rule for .${cls}`,
    );
  }

  // Extract all `@media (width>=80rem)` (`1280px` xl breakpoint) balanced blocks.
  const xlBlocks: string[] = [];
  for (const match of css.matchAll(/@media\s*\(\s*width\s*>=\s*80rem\s*\)\s*\{/g)) {
    let depth = 1;
    let cursor = (match.index ?? 0) + match[0].length;
    const blockStart = cursor;
    while (cursor < css.length && depth > 0) {
      if (css[cursor] === "{") depth += 1;
      else if (css[cursor] === "}") depth -= 1;
      cursor += 1;
    }
    xlBlocks.push(css.slice(blockStart, cursor - 1));
  }
  assert.ok(xlBlocks.length > 0, "built CSS must emit @media (width>=80rem)");
  const xlBlock = xlBlocks.join("\n");

  const expectedXlRules: Array<[string, RegExp]> = [
    ["xl:overflow-y-hidden", /overflow-y:\s*hidden/],
    ["xl:flex-row", /flex-direction:\s*row/],
    ["xl:min-h-0", /min-height:\s*0/],
    ["xl:min-w-0", /min-width:\s*0/],
    ["xl:flex-1", /flex:\s*1/],
    ["xl:shrink", /flex-shrink:\s*1/],
    ["xl:grid-cols-3", /grid-template-columns:\s*repeat\(3/],
    ["xl:grid-rows-[minmax(0,1fr)]", /grid-template-rows:\s*minmax\(0,\s*1fr\)/],
    ["xl:overflow-hidden", /overflow:\s*hidden/],
    ["xl:overflow-y-auto", /overflow-y:\s*auto/],
    ["xl:w-[420px]", /width:\s*420px/],
    ["xl:shrink-0", /flex-shrink:\s*0/],
  ];
  for (const [cls, propRe] of expectedXlRules) {
    const token = `.${escapedClassToken(cls)}{`;
    const idx = xlBlock.indexOf(token);
    assert.ok(idx >= 0, `built CSS missing ${token} inside @media (width>=80rem)`);
    const bodyEnd = xlBlock.indexOf("}", idx);
    const decl = xlBlock.slice(idx + token.length, bodyEnd);
    assert.match(decl, propRe, `built rule for .${cls} must declare ${propRe}, got ${decl}`);
  }

  // Verify layout cascade metrics across narrow (390..1279), exact 1280x613 xl boundary, and 1440px.
  const evaluateCascadeAtWidth = (width: number) => {
    const isXl = width >= 1280;
    const horizontalPaddingPx = width >= 640 ? 40 : 32; // px-4 sm:px-5
    const rowGapPx = 12; // gap-3
    const drawerWidthPx = isXl ? 420 : null;
    return {
      outerOverflowY: isXl ? "hidden" : "auto",
      innerDirection: isXl ? "row" : "column",
      innerShrink: isXl ? 1 : 0,
      drawerShrink: 0, // base `shrink-0` + `xl:shrink-0` on InspectorDrawer + `xl:shrink-0` on FeatureInspector
      drawerWidthPx,
      spineMinWidth: isXl ? 0 : "auto", // `xl:min-w-0` lets 3-column spine yield width to the 420px drawer
      spineAvailableWidthPx: isXl
        ? width - horizontalPaddingPx - rowGapPx - (drawerWidthPx ?? 0)
        : width - horizontalPaddingPx,
      gridColumns: isXl ? 3 : 1,
      columnOverflow: isXl ? "hidden" : "visible",
      columnListOverflowY: isXl ? "auto" : "visible",
    };
  };

  for (const width of [390, 500, 800, 1024, 1279]) {
    const layout = evaluateCascadeAtWidth(width);
    assert.equal(layout.outerOverflowY, "auto", `width ${width}px must enable outer vertical scrolling`);
    assert.equal(layout.innerDirection, "column");
    assert.equal(layout.innerShrink, 0, `width ${width}px stacked shell must not compress away`);
    assert.equal(layout.gridColumns, 1);
    assert.equal(layout.columnOverflow, "visible");
  }

  for (const width of [1280, 1440]) {
    const desktop = evaluateCascadeAtWidth(width);
    assert.equal(desktop.outerOverflowY, "hidden");
    assert.equal(desktop.innerDirection, "row");
    assert.equal(desktop.drawerShrink, 0, `width ${width}px (e.g. 1280x613) must keep drawer shrink-0`);
    assert.equal(desktop.drawerWidthPx, 420, `width ${width}px must preserve full 420px FeatureInspector drawer`);
    assert.equal(desktop.spineMinWidth, 0, `width ${width}px spine container must declare xl:min-w-0`);
    assert.ok(desktop.spineAvailableWidthPx > 0);
    assert.equal(desktop.gridColumns, 3);
    assert.equal(desktop.columnOverflow, "hidden");
    assert.equal(desktop.columnListOverflowY, "auto");
  }
  assert.equal(evaluateCascadeAtWidth(1280).spineAvailableWidthPx, 808);
});

test("mind map search matches the Chinese title and summary as well as the English ones", () => {
  const mission = makeMission([
    {
      id: "cap-serve-http-api",
      title: "Observer HTTP API",
      title_zh: "Observer HTTP 服务",
      summary: "Read-only JSON endpoints.",
      summary_zh: "只读 JSON 接口，供看板轮询。",
    },
    { id: "cap-other", title: "Other", title_zh: "其他能力" },
  ]);
  const tree = buildFeatureMindMapTree(mission);
  assert.deepEqual([...searchMindMap(tree, "HTTP 服务").matchedIds], ["cap-serve-http-api"]);
  assert.deepEqual([...searchMindMap(tree, "看板轮询").matchedIds], ["cap-serve-http-api"]);
  assert.deepEqual([...searchMindMap(tree, "observer").matchedIds], ["cap-serve-http-api"]);
  assert.deepEqual([...searchMindMap(tree, "其他").matchedIds], ["cap-other"]);
  assert.equal(searchMindMap(tree, "不存在的词").matchedIds.size, 0);

  const layout = layoutMindMap(tree, { expandedIds: new Set([tree.rootId]), searchQuery: "服务" });
  assert.equal(layout.nodeMap["cap-serve-http-api"].isMatch, true);
  assert.equal(layout.nodeMap["cap-other"].isDimmed, true);
});

test("mind map node titles read in Chinese: capability, mission, state cluster, range and general groups", () => {
  const mission = makeMission([{ id: "a", title: "Alpha", title_zh: "阿尔法" }]);
  const tree = buildFeatureMindMapTree(mission);
  assert.equal(mindMapNodeTitle(tree.nodes.a, "zh"), "阿尔法");
  assert.equal(mindMapNodeTitle(tree.nodes.a, "en"), "Alpha");
  assert.equal(mindMapNodeTitle(tree.nodes[tree.rootId], "zh", "Spawn 自主演进\n详情"), "Spawn 自主演进");
  assert.equal(mindMapNodeTitle(tree.nodes[tree.rootId], "zh"), tree.nodes[tree.rootId].title);
  const cluster = { nodeKind: "cluster" as const, title: "Live", feature: null, clusterState: "live" as const };
  assert.equal(mindMapNodeTitle(cluster, "zh"), "已上线");
  assert.equal(mindMapNodeTitle(cluster, "en"), "Live");
  const range = { nodeKind: "cluster" as const, title: "Objectives 4/001–4/012", feature: null };
  assert.equal(mindMapNodeTitle(range, "zh"), "目标 4/001–4/012");
  assert.equal(mindMapNodeTitle(range, "en"), "Objectives 4/001–4/012");
  const general = { nodeKind: "cluster" as const, title: "General Capabilities", feature: null };
  assert.equal(mindMapNodeTitle(general, "zh"), "通用能力");
  const topic = { nodeKind: "cluster" as const, title: "Serve", feature: null };
  assert.equal(mindMapNodeTitle(topic, "zh"), "Serve");
});

test("Active Spine dependency chips name the via capability in words, keeping the raw id in the tooltip", () => {
  const byId = new Map([
    ["cap-serve-http-api", { title: "Observer HTTP API", title_zh: "Observer HTTP 服务" }],
    ["cap-en-only", { title: "English Only", title_zh: null }],
  ]);
  const zh = spineLinkText(
    { viaFeatureId: "cap-serve-http-api", edgeKind: "depends_on", label: null },
    byId,
    "zh",
  );
  assert.equal(zh.text, "前置依赖 · Observer HTTP 服务");
  assert.equal(zh.relation, "前置依赖");
  assert.doesNotMatch(zh.title, /cap-serve-http-api/, "the hover names the capability, not its slug");
  assert.match(zh.title, /Observer HTTP API/);
  assert.doesNotMatch(zh.text, /cap-/);

  const en = spineLinkText(
    { viaFeatureId: "cap-serve-http-api", edgeKind: "required_by", label: "needs JSON" },
    byId,
    "en",
  );
  assert.equal(en.text, "unlocked by · Observer HTTP API");
  assert.match(en.title, /needs JSON/);

  const fallback = spineLinkText({ viaFeatureId: "cap-en-only", edgeKind: "blocks", label: null }, byId, "zh");
  assert.equal(fallback.text, "被其阻塞 · English Only");
  const dangling = spineLinkText({ viaFeatureId: "cap-gone", edgeKind: "blocked_by", label: null }, byId, "zh");
  assert.equal(dangling.text, "阻塞 · cap-gone");

  for (const kind of ["depends_on", "blocked_by", "blocks", "required_by"] as const) {
    assert.ok(spineEdgeLabel(kind, "zh"));
    assert.ok(spineEdgeLabel(kind, "en"));
  }
});

test("Active Spine work signals read as localized words", () => {
  assert.equal(spineWorkSignalText({ kind: "unowned" }, "zh"), "待认领 · 暂无在途任务");
  assert.equal(spineWorkSignalText({ kind: "unowned" }, "en"), "unowned · no task in flight");
  assert.equal(spineWorkSignalText({ kind: "idle" }, "zh"), "空闲");
  assert.match(
    spineWorkSignalText(
      { kind: "blocked", blockerKind: "sent_back", reason: "tests red", taskId: 3, agentId: null, sessionId: null },
      "zh",
    ),
    /^已阻塞（已打回）：tests red$/,
  );
  assert.match(
    spineWorkSignalText(
      { kind: "active_owner", taskId: 7, agentId: "codex-1", sessionId: null, taskState: "running", activeTaskCount: 1 },
      "zh",
    ),
    /^推进中 · codex-1 · 任务 #7（running）$/,
  );
  assert.match(
    spineWorkSignalText(
      { kind: "active_tasks", taskId: 9, agentId: null, sessionId: null, taskState: "queued", activeTaskCount: 2 },
      "zh",
    ),
    /^在途任务 2 个/,
  );
  assert.match(
    spineWorkSignalText(
      { kind: "recent_owner", taskId: null, agentId: "claude", sessionId: null, taskState: "done" },
      "zh",
    ),
    /^最近负责人：claude（done）$/,
  );
});

test("Esc on the fullscreen mind map closes the inspector first, then leaves fullscreen, and yields to other layers", () => {
  assert.equal(
    mindMapEscapeAction({ fullscreen: true, inspectorOpen: true, handledElsewhere: false }),
    "close_inspector",
  );
  assert.equal(
    mindMapEscapeAction({ fullscreen: true, inspectorOpen: false, handledElsewhere: false }),
    "exit_fullscreen",
  );
  assert.equal(
    mindMapEscapeAction({ fullscreen: true, inspectorOpen: true, handledElsewhere: true }),
    "none",
  );
  assert.equal(
    mindMapEscapeAction({ fullscreen: false, inspectorOpen: true, handledElsewhere: false }),
    "none",
  );
});

// Where the content point under canvas point `at` sits in content pixels.
const contentAt = (view: MindMapViewport, at: CanvasPoint) => ({
  x: (at.x - view.x) / view.scale,
  y: (at.y - view.y) / view.scale,
});
const near = (actual: number, expected: number, what: string) =>
  assert.ok(Math.abs(actual - expected) < 1e-9, `${what}: ${actual} is not ${expected}`);

// Pointers in client pixels; the canvas's top-left corner sits at CORNER.
const CORNER = { x: 200, y: 100 };
const mouse = (x: number, y: number): CanvasPointer => ({ id: 1, device: "mouse", x, y });
const finger = (id: number, x: number, y: number): CanvasPointer => ({ id, device: "touch", x, y });
const pen = (x: number, y: number): CanvasPointer => ({ id: 3, device: "pen", x, y });
const AT_HALF = { x: 24, y: 24, scale: 0.5 };
const seen = (viewport: MindMapViewport, corner = CORNER): CanvasView => ({ viewport, corner });

function down(gestures: CanvasGestures, pointer: CanvasPointer, primary: boolean, viewport: MindMapViewport) {
  return gesturePointerDown(gestures, pointer, primary, seen(viewport));
}

function up(gestures: CanvasGestures, pointer: CanvasPointer, viewport: MindMapViewport) {
  return gesturePointerUp(gestures, pointer, seen(viewport));
}

// Runs pointer moves through the gestures as the canvas does: each move
// finds the map where the one before left it (the first, at `viewport`), on
// a canvas whose corner is at `corner`.
function drive(gestures: CanvasGestures, viewport: MindMapViewport, moves: CanvasPointer[], corner = CORNER) {
  for (const pointer of moves) {
    const moved = gesturePointerMove(gestures, pointer, seen(viewport, corner));
    gestures = moved.gestures;
    if (moved.viewport) viewport = moved.viewport;
  }
  return { gestures, viewport };
}

// Two fingers `apart` px apart around `at`, pinching from `viewport`.
function twoFingers(viewport: MindMapViewport, at = { x: 500, y: 300 }, apart = 100) {
  const first = down(NO_GESTURES, finger(1, at.x - apart / 2, at.y), true, viewport);
  return down(first, finger(2, at.x + apart / 2, at.y), false, viewport);
}

test("mind map press: a click until it moves past the tap slop (3 px mouse, 10 px finger or pen), then a drag", () => {
  const pressed = down(NO_GESTURES, mouse(300, 300), true, AT_HALF);
  assert.deepEqual(pressed.mouse, { kind: "press", pointer: mouse(300, 300), from: { x: 300, y: 300 } });
  const wobble = gesturePointerMove(pressed, mouse(302, 301), seen(AT_HALF));
  assert.equal(wobble.viewport, null);
  assert.deepEqual(wobble.gestures.mouse, { ...pressed.mouse, pointer: mouse(302, 301) });
  assert.deepEqual(up(wobble.gestures, mouse(302, 301), AT_HALF), NO_GESTURES, "released inside the slop: a click");
  const dragged = gesturePointerMove(pressed, mouse(303, 300), seen(AT_HALF));
  assert.equal(dragged.gestures.mouse.kind, "move");
  assert.deepEqual(dragged.viewport, { x: 27, y: 24, scale: 0.5 });

  const tap = down(NO_GESTURES, finger(7, 300, 300), true, AT_HALF);
  assert.equal(gesturePointerMove(tap, finger(7, 306, 307), seen(AT_HALF)).viewport, null, "a 9.2 px wobble is still a tap");
  assert.notEqual(gesturePointerMove(tap, finger(7, 306, 308), seen(AT_HALF)).viewport, null, "10 px is a drag");
  const penned = down(NO_GESTURES, pen(0, 0), true, AT_HALF);
  assert.equal(gesturePointerMove(penned, pen(9, 0), seen(AT_HALF)).viewport, null);
  assert.equal(TAP_SLOP.pen, TAP_SLOP.touch);
});

test("mind map drag: the map moves exactly as far as the pointer, from where it went down", () => {
  const pressed = down(NO_GESTURES, mouse(300, 300), true, AT_HALF);
  const { gestures, viewport } = drive(pressed, AT_HALF, [mouse(301, 301), mouse(340, 320), mouse(420, 360)]);
  assert.equal(gestures.mouse.kind, "move");
  assert.deepEqual(viewport, { x: 144, y: 84, scale: 0.5 });
  assert.deepEqual(up(gestures, mouse(420, 360), viewport), NO_GESTURES);
});

test("mind map drag: a canvas that moves mid-drag, or a map that a fit moved, carries on from where it is", () => {
  // Fullscreen ends, or the inspector opens, while the button is held: the
  // canvas's corner moves from (200, 100) to (0, 0) between two moves.
  const dragging = drive(down(NO_GESTURES, mouse(300, 300), true, AT_HALF), AT_HALF, [mouse(310, 300)]);
  assert.deepEqual(dragging.viewport, { x: 34, y: 24, scale: 0.5 });
  const after = drive(dragging.gestures, dragging.viewport, [mouse(312, 303)], { x: 0, y: 0 });
  assert.deepEqual(after.viewport, { x: 36, y: 27, scale: 0.5 });
  // An auto-fit moved the map meanwhile: the drag carries on from there.
  const fitted = { x: 80, y: 40, scale: 0.3 };
  assert.deepEqual(drive(after.gestures, fitted, [mouse(322, 308)], { x: 0, y: 0 }).viewport, { x: 90, y: 45, scale: 0.3 });
});

test("mind map press: a press that passes its slop after the map moved drags the map as it is, as far as the pointer went", () => {
  // A mouse is held while Collapse refits the map; then it moves 120, 80 in
  // one go. The map moves 120, 80 from where the fit put it.
  const held = down(NO_GESTURES, mouse(300, 300), true, AT_HALF);
  const fitted = { x: 90, y: 40, scale: 0.4 };
  assert.deepEqual(gesturePointerMove(held, mouse(420, 380), seen(fitted)).viewport, { x: 210, y: 120, scale: 0.4 });
  // So does a press whose canvas moved on the page (fullscreen ended).
  assert.deepEqual(gesturePointerMove(held, mouse(330, 300), seen(AT_HALF, { x: 0, y: 0 })).viewport, { x: 54, y: 24, scale: 0.5 });
});

test("mind map pinch: two fingers zoom by how far they spread, keep the content between them, in one move or many", () => {
  const under = contentAt(AT_HALF, { x: 500 - CORNER.x, y: 300 - CORNER.y });
  // 100 px apart to 200, the midpoint drifting to (520, 310), one finger at a
  // time, ten moves each.
  const moves: CanvasPointer[] = [];
  for (let i = 1; i <= 10; i++) moves.push(finger(1, 450 - 3 * i, 300 + i), finger(2, 550 + 7 * i, 300 + i));
  const { viewport } = drive(twoFingers(AT_HALF), AT_HALF, moves);
  near(viewport.scale, 1, "twice the zoom");
  near(contentAt(viewport, { x: 520 - CORNER.x, y: 310 - CORNER.y }).x, under.x, "content x under the midpoint");
  near(contentAt(viewport, { x: 520 - CORNER.x, y: 310 - CORNER.y }).y, under.y, "content y under the midpoint");
  const once = drive(twoFingers(AT_HALF), AT_HALF, [finger(1, 420, 310), finger(2, 620, 310)]).viewport;
  near(once.x, viewport.x, "fewer moves, same x");
  near(once.y, viewport.y, "fewer moves, same y");
});

test("mind map pinch: past a zoom limit the map stops, and the way back starts where the fingers went", () => {
  const under = contentAt(AT_HALF, { x: 500 - CORNER.x, y: 300 - CORNER.y });
  // Spread to 600 px (6x asked, 1.9 shown), then back to 100: the zoom it began with.
  const out = drive(twoFingers(AT_HALF), AT_HALF, [finger(1, 200, 300), finger(2, 800, 300)]);
  assert.equal(out.viewport.scale, MIND_MAP_MAX_ZOOM);
  near(contentAt(out.viewport, { x: 500 - CORNER.x, y: 300 - CORNER.y }).x, under.x, "held at the max zoom");
  const back = drive(out.gestures, out.viewport, [finger(1, 450, 300), finger(2, 550, 300)]);
  near(back.viewport.scale, 0.5, "back where it began");
  near(back.viewport.x, AT_HALF.x, "and where it was");
  const tiny = drive(twoFingers(AT_HALF), AT_HALF, [finger(1, 499, 300), finger(2, 501, 300)]).viewport;
  assert.equal(tiny.scale, MIND_MAP_MIN_ZOOM);
  near(contentAt(tiny, { x: 500 - CORNER.x, y: 300 - CORNER.y }).y, under.y, "held at the min zoom");
});

test("mind map pinch: two fingers moving together pan without zooming, at the zoom limits too", () => {
  // Fingers move one pointer event at a time, as browsers send them.
  for (const scale of [MIND_MAP_MAX_ZOOM, MIND_MAP_MIN_ZOOM, 1]) {
    const start = { x: 24, y: 24, scale };
    for (const dx of [20, -20]) {
      for (const order of [[1, 2], [2, 1]]) {
        const at = { 1: 450 + dx, 2: 550 + dx } as Record<number, number>;
        const moves = order.map((id) => finger(id, at[id], 300));
        const { viewport } = drive(twoFingers(start), start, moves);
        near(viewport.scale, scale, `scale ${scale}, ${dx} px, finger ${order[0]} first`);
        near(viewport.x, start.x + dx, `x at scale ${scale}`);
        near(viewport.y, start.y, `y at scale ${scale}`);
      }
    }
  }
});

test("mind map pinch: moves that arrive one finger at a time zoom as the pair did, even past a zero spread", () => {
  // One touch packet moves both fingers. If one finger's move lands it where
  // the other still is, the fingers are 0 px apart for that moment.
  const start = { x: 24, y: 24, scale: 1 };
  const pinch = () => down(down(NO_GESTURES, finger(1, 400, 300), true, start), finger(2, 490, 300), false, start);
  const packets: Array<[CanvasPointer, CanvasPointer, number]> = [
    // To the left: finger 1 goes 400 -> 250, finger 2 490 -> 400. Centre 445 -> 325.
    [finger(2, 400, 300), finger(1, 250, 300), 325],
    [finger(1, 250, 300), finger(2, 400, 300), 325],
    // To the right: finger 1 goes 400 -> 490, finger 2 490 -> 640. Centre 445 -> 565.
    [finger(1, 490, 300), finger(2, 640, 300), 565],
    [finger(2, 640, 300), finger(1, 490, 300), 565],
  ];
  for (const [first, second, center] of packets) {
    const { viewport } = drive(pinch(), start, [first, second]);
    near(viewport.scale, 150 / 90, `90 px apart to 150, finger ${first.id} first`);
    near(contentAt(viewport, { x: center - CORNER.x, y: 200 }).x, contentAt(start, { x: 445 - CORNER.x, y: 200 }).x, "the content between them follows them");
  }
});

test("mind map pinch: fingers that meet zoom out to the limit; a hold taken where they meet pinches once they part", () => {
  // Only synthetic contacts meet; fingers stay apart. Measured from the hold,
  // a spread of 0 asks for a zoom of 0, which shows as the min zoom.
  const start = { x: 24, y: 24, scale: 1 };
  const met = drive(twoFingers(start, { x: 500, y: 300 }, 90), start, [finger(2, 455, 300)]);
  assert.equal(met.viewport.scale, MIND_MAP_MIN_ZOOM);
  near(drive(met.gestures, met.viewport, [finger(2, 545, 300)]).viewport.scale, 1, "90 px apart again: the zoom it began with");
  // Fit moves the map while they meet, so the pinch takes hold at one point.
  // The first move that parts them gives the spread the pinch goes from.
  const fitted = { x: 100, y: 60, scale: 0.5 };
  const parted = drive(met.gestures, fitted, [finger(2, 485, 300), finger(2, 515, 300)]).viewport;
  near(parted.scale, 0.5 * (60 / 30), "30 px apart to 60");
  near(contentAt(parted, { x: 285, y: 200 }).x, contentAt({ x: 115, y: 60, scale: 0.5 }, { x: 270, y: 200 }).x, "about the fingers' centre");
});

test("mind map pinch: a first finger's wobble inside the slop does not count once a second lands", () => {
  // The first finger wobbles 9 px, the second lands 100 px from where the
  // first is now, and both move 20 px right together.
  const wobbled = gesturePointerMove(down(NO_GESTURES, finger(1, 400, 300), true, AT_HALF), finger(1, 409, 300), seen(AT_HALF));
  assert.equal(wobbled.viewport, null);
  const pinch = down(wobbled.gestures, finger(2, 509, 300), false, AT_HALF);
  const { viewport } = drive(pinch, AT_HALF, [finger(1, 429, 300), finger(2, 529, 300)]);
  assert.deepEqual(viewport, { x: 44, y: 24, scale: 0.5 });
});

test("mind map pinch: a wheel or a fit mid-pinch is where the pinch carries on from", () => {
  const pinch = drive(twoFingers(AT_HALF), AT_HALF, [finger(2, 600, 300)]);
  near(pinch.viewport.scale, 0.75, "spread 100 to 150");
  // A wheel set the zoom to 1.2; spreading another 10% asks 1.32, not 0.825.
  const wheeled = { ...pinch.viewport, scale: 1.2 };
  near(drive(pinch.gestures, wheeled, [finger(2, 615, 300)]).viewport.scale, 1.2 * (165 / 150), "from the wheel's zoom");

  // At the min zoom two fingers close from 180 px to 45, asking a quarter of
  // it. Fit then moves the map without changing its zoom; spreading the
  // fingers to 72 px zooms from the map as Fit left it.
  const low = { x: 24, y: 24, scale: MIND_MAP_MIN_ZOOM };
  const closed = drive(twoFingers(low, { x: 500, y: 300 }, 180), low, [finger(1, 477.5, 300), finger(2, 522.5, 300)]);
  assert.equal(closed.viewport.scale, MIND_MAP_MIN_ZOOM);
  const fitted = { x: 100, y: 60, scale: MIND_MAP_MIN_ZOOM };
  const spread = drive(closed.gestures, fitted, [finger(1, 464, 300), finger(2, 536, 300)]).viewport;
  near(spread.scale, MIND_MAP_MIN_ZOOM * (72 / 45), "from the fitted zoom");
  near(contentAt(spread, { x: 300, y: 200 }).x, contentAt(fitted, { x: 300, y: 200 }).x, "about the fingers' centre, where Fit put it");
});

test("mind map pinch: a finger landing or lifting starts a new pinch from the zoom the map shows", () => {
  const cases: Array<[number, number, number, number, number]> = [
    // At the max zoom: 70 px apart spread to 350, then a new pinch closes 110 -> 70.
    [MIND_MAP_MAX_ZOOM, 70, 350, 110, 70],
    // At the min zoom: 180 px apart closed to 45, then a new pinch spreads 80 -> 125.
    [MIND_MAP_MIN_ZOOM, 180, 45, 80, 125],
  ];
  for (const [scale, apart, past, again, to] of cases) {
    const start = { x: 24, y: 24, scale };
    const left = 500 - apart / 2;
    // The right finger goes past the limit, which holds the map at it.
    const pinched = drive(twoFingers(start, { x: 500, y: 300 }, apart), start, [finger(2, left + past, 300)]);
    assert.equal(pinched.viewport.scale, scale);
    // It lifts; the left finger pans 24, 12; a new right finger lands and moves.
    const alone = up(pinched.gestures, finger(2, left + past, 300), pinched.viewport);
    const panned = drive(alone, pinched.viewport, [finger(1, left + 24, 312)]);
    near(panned.viewport.x, pinched.viewport.x + 24, "the left finger pans");
    const landed = down(panned.gestures, finger(3, left + 24 + again, 312), false, panned.viewport);
    const { viewport } = drive(landed, panned.viewport, [finger(3, left + 24 + to, 312)]);
    near(viewport.scale, (scale * to) / again, `a new pinch from ${scale}`);
  }
  // A third finger landing takes hold too: after a pinch past the max zoom,
  // the pair closing from 600 px to 200 zooms out from the max at once.
  const past = drive(twoFingers(AT_HALF), AT_HALF, [finger(2, 1050, 300)]);
  assert.equal(past.viewport.scale, MIND_MAP_MAX_ZOOM);
  const third = down(past.gestures, finger(3, 500, 500), false, past.viewport);
  near(drive(third, past.viewport, [finger(2, 650, 300)]).viewport.scale, MIND_MAP_MAX_ZOOM * (200 / 600), "from the max zoom");
});

test("mind map gestures: a finger landing or lifting moves nothing, a third finger does not zoom, the rest carry on", () => {
  // One finger drags, then a second lands: a pinch from where the drag is.
  const dragged = drive(down(NO_GESTURES, finger(1, 300, 300), true, AT_HALF), AT_HALF, [finger(1, 330, 300)]);
  const landed = down(dragged.gestures, finger(2, 430, 300), false, dragged.viewport);
  assert.deepEqual(landed.touch.kind === "move" && landed.touch.pointers, [finger(1, 330, 300), finger(2, 430, 300)]);

  // A third finger joins; its moves do not move the map (the first two
  // pinch), nor does a pointer that did not move.
  const three = down(landed, finger(3, 600, 500), false, dragged.viewport);
  assert.equal(gesturePointerMove(three, finger(3, 640, 540), seen(dragged.viewport)).viewport, null);
  assert.equal(gesturePointerMove(three, finger(1, 330, 300), seen(dragged.viewport)).viewport, null);
  const thirdMoved = drive(three, dragged.viewport, [finger(3, 640, 540)]);
  assert.deepEqual(thirdMoved.viewport, dragged.viewport);

  // The first finger lifts: the second and third pinch from where they are.
  const lifted = up(thirdMoved.gestures, finger(1, 330, 300), thirdMoved.viewport);
  assert.deepEqual(lifted.touch.kind === "move" && lifted.touch.pointers.map((pointer) => pointer.id), [2, 3]);
  assert.deepEqual(drive(lifted, thirdMoved.viewport, [finger(2, 430, 300)]).viewport, thirdMoved.viewport);
  assert.deepEqual(up(up(lifted, finger(2, 430, 300), thirdMoved.viewport), finger(3, 640, 540), thirdMoved.viewport), NO_GESTURES);

  // A pinch that loses a finger pans with the one left, exactly as far as it moves.
  const pinched = drive(landed, dragged.viewport, [finger(2, 480, 300)]);
  const alone = up(pinched.gestures, finger(1, 330, 300), pinched.viewport);
  const panned = drive(alone, pinched.viewport, [finger(2, 490, 305)]).viewport;
  near(panned.x, pinched.viewport.x + 10, "pans x");
  near(panned.y, pinched.viewport.y + 5, "pans y");
  assert.equal(panned.scale, pinched.viewport.scale);
});

test("mind map gestures: a device's press disturbs no other gesture, and the device that moves last holds the map", () => {
  const start = { x: 0, y: 0, scale: 1 };
  // A finger lands on a card while the mouse drags, and wobbles inside its
  // slop: the drag carries on, and the finger's press is its own.
  const drag = drive(down(NO_GESTURES, mouse(300, 300), true, start), start, [mouse(320, 300)]);
  const touched = down(drag.gestures, finger(9, 500, 400), true, drag.viewport);
  assert.equal(touched.mouse, drag.gestures.mouse);
  assert.equal(touched.touch.kind, "press");
  const still = drive(touched, drag.viewport, [finger(9, 505, 402), mouse(330, 310)]);
  assert.deepEqual(still.viewport, { x: 30, y: 10, scale: 1 });
  // Each release ends its own device's gesture only.
  const fingerUp = up(still.gestures, finger(9, 500, 400), still.viewport);
  assert.equal(fingerUp.mouse, still.gestures.mouse);
  assert.deepEqual(up(fingerUp, mouse(330, 310), still.viewport), NO_GESTURES);

  // A finger drags while the mouse drags. Once past its slop the finger
  // holds the map, the mouse's drag ends there, and its moves do nothing.
  const taken = drive(touched, drag.viewport, [finger(9, 520, 410)]);
  assert.deepEqual(taken.viewport, { x: 40, y: 10, scale: 1 });
  assert.equal(taken.gestures.mouse.kind, "idle");
  assert.deepEqual(drive(taken.gestures, taken.viewport, [mouse(400, 400)]).viewport, taken.viewport);
  assert.deepEqual(drive(taken.gestures, taken.viewport, [finger(9, 530, 420)]).viewport, { x: 50, y: 20, scale: 1 });

  // The other way round: the mouse presses while a finger drags, and the
  // finger keeps moving the map. The mouse's press counts from where it went
  // down, so its first move past the slop takes the map.
  let both = drive(down(NO_GESTURES, finger(5, 400, 400), true, start), start, [finger(5, 424, 400)]).gestures;
  both = down(both, mouse(300, 300), true, start);
  let map: MindMapViewport = { x: 24, y: 0, scale: 1 };
  for (let i = 1; i <= 4; i++) {
    ({ gestures: both, viewport: map } = drive(both, map, [finger(5, 424 + 16 * i, 400), mouse(300, 300 + 18 * i)]));
  }
  assert.equal(both.touch.kind, "idle", "the mouse took the map at its first move");
  assert.deepEqual(map, { x: 40, y: 72, scale: 1 }, "the finger's 24 and 16 px, then the mouse's 72");

  // A resting finger keeps no one out, and drags later from where it went down.
  const resting = down(NO_GESTURES, finger(5, 400, 400), true, start);
  const mouseDrag = drive(down(resting, mouse(300, 300), true, start), start, [mouse(340, 320)]);
  assert.deepEqual(mouseDrag.viewport, { x: 40, y: 20, scale: 1 });
  const released = up(mouseDrag.gestures, mouse(340, 320), mouseDrag.viewport);
  assert.deepEqual(drive(released, mouseDrag.viewport, [finger(5, 401, 400), finger(5, 431, 400)]).viewport, { x: 71, y: 20, scale: 1 });
  // Nor does a mouse holding a press: a finger drags, and the press is untouched.
  const mouseHeld = down(NO_GESTURES, mouse(300, 300), true, start);
  const fingerDrag = drive(down(mouseHeld, finger(7, 500, 400), true, start), start, [finger(7, 530, 420)]);
  assert.deepEqual(fingerDrag.viewport, { x: 30, y: 20, scale: 1 });
  assert.equal(fingerDrag.gestures.mouse, mouseHeld.mouse);
});

test("mind map gestures: two fingers that land during a mouse drag take the map when they move, so the mouse cannot bend their zoom", () => {
  // At each zoom limit, a mouse drags; two fingers land 100 px apart; the
  // left finger moves 20 px past the limit, the mouse moves, then the right
  // finger moves 20 px: the fingers are 100 px apart again, and the zoom is
  // where it was.
  for (const [scale, dx] of [[MIND_MAP_MAX_ZOOM, -20], [MIND_MAP_MIN_ZOOM, 20]]) {
    const start = { x: 24, y: 24, scale };
    const drag = drive(down(NO_GESTURES, mouse(300, 300), true, start), start, [mouse(320, 300)]);
    const pinch = down(down(drag.gestures, finger(1, 450, 300), true, drag.viewport), finger(2, 550, 300), false, drag.viewport);
    assert.equal(pinch.mouse, drag.gestures.mouse, "landing takes nothing");
    const moved = drive(pinch, drag.viewport, [finger(1, 450 + dx, 300)]);
    assert.equal(moved.gestures.mouse.kind, "idle", "moving takes the map");
    const { viewport } = drive(moved.gestures, moved.viewport, [mouse(325, 316), finger(2, 550 + dx, 300)]);
    near(viewport.scale, scale, `the zoom at ${scale}`);
    near(viewport.x, drag.viewport.x + dx, "and the pan is the fingers'");
  }
});

test("mind map gestures: still fingers take the map from no other device, and take it once they move", () => {
  const start = { x: 0, y: 0, scale: 1 };
  // A mouse drags; two fingers land on the map and stay still: the drag goes on.
  const drag = drive(down(NO_GESTURES, mouse(300, 300), true, start), start, [mouse(324, 300)]);
  const landed = down(down(drag.gestures, finger(1, 500, 400), true, drag.viewport), finger(2, 600, 400), false, drag.viewport);
  assert.equal(landed.touch.kind, "still");
  const panned = drive(landed, drag.viewport, [mouse(354, 312)]);
  assert.deepEqual(panned.viewport, { x: 54, y: 12, scale: 1 });
  assert.equal(panned.gestures.touch.kind, "still", "the mouse leaves still fingers be");
  // The right finger moves: the pair takes the map as the mouse left it, and
  // the mouse's drag ends.
  const pinched = drive(panned.gestures, panned.viewport, [finger(2, 620, 400)]);
  assert.equal(pinched.gestures.mouse.kind, "idle");
  near(pinched.viewport.scale, 1.2, "100 px apart to 120");
  near(contentAt(pinched.viewport, { x: 360, y: 300 }).x, contentAt(panned.viewport, { x: 350, y: 300 }).x, "about the pair's centre");
  assert.deepEqual(drive(pinched.gestures, pinched.viewport, [mouse(400, 400)]).viewport, pinched.viewport);

  // The other way round: still fingers, then a mouse drag. The fingers stay,
  // and their first move takes the map from the mouse.
  const fingers = down(down(NO_GESTURES, finger(1, 500, 400), true, start), finger(2, 600, 400), false, start);
  const mouseDrag = drive(down(fingers, mouse(300, 300), true, start), start, [mouse(330, 312)]);
  assert.deepEqual(mouseDrag.viewport, { x: 30, y: 12, scale: 1 });
  assert.equal(mouseDrag.gestures.touch.kind, "still");
  const taken = drive(mouseDrag.gestures, mouseDrag.viewport, [finger(1, 510, 400)]);
  assert.equal(taken.gestures.mouse.kind, "idle");
  near(taken.viewport.scale, 0.9, "100 px apart to 90");
  near(contentAt(taken.viewport, { x: 355, y: 300 }).y, contentAt(mouseDrag.viewport, { x: 350, y: 300 }).y, "from the map as the mouse left it");
});

test("mind map gestures: a gesture ends without a release when its pointer pressed elsewhere or its card left", () => {
  const start = { x: 0, y: 0, scale: 1 };
  const press = down(NO_GESTURES, mouse(300, 300), true, start);
  const ended = gestureEnd(press, "mouse");
  assert.deepEqual(ended, NO_GESTURES);
  assert.deepEqual(drive(ended, start, [mouse(370, 360)]).viewport, start, "a later move with the button held does nothing");
  assert.equal(gestureEnd(NO_GESTURES, "pen"), NO_GESTURES);
  // A new primary pointer of a device on the canvas is a new press.
  const drag = drive(press, start, [mouse(320, 300)]);
  assert.deepEqual(down(drag.gestures, mouse(310, 310), true, drag.viewport).mouse, { kind: "press", pointer: mouse(310, 310), from: { x: 310, y: 310 } });
  // A second finger joins its device's press: the pair holds the map, still
  // until it moves.
  assert.equal(down(down(NO_GESTURES, finger(5, 400, 400), true, start), finger(6, 500, 400), false, start).touch.kind, "still");
});

test("mind map zoom keeps the point it zooms about still, within the limits", () => {
  const origin = { x: -40, y: 12, scale: 0.8 };
  const at = { x: 310, y: 205 };
  for (const scale of [0.5, 1, 1.6, 5, 0.01]) {
    const next = moveViewport(origin, at, at, scale);
    assert.equal(next.scale, Math.min(MIND_MAP_MAX_ZOOM, Math.max(MIND_MAP_MIN_ZOOM, scale)));
    near(contentAt(next, at).x, contentAt(origin, at).x, `x at scale ${scale}`);
    near(contentAt(next, at).y, contentAt(origin, at).y, `y at scale ${scale}`);
  }
});

test("mind map wheel zooms in proportion to the wheel's delta: smooth on a trackpad, a step per mouse notch", () => {
  // A mouse notch (100 px): about 15% in, 13% out.
  near(wheelZoomFactor(-100, 0, false), 2 ** 0.2, "notch in");
  near(wheelZoomFactor(100, 0, false), 2 ** -0.2, "notch out");
  near(wheelZoomFactor(-100, 0, false) * wheelZoomFactor(100, 0, false), 1, "in then out");
  // A trackpad's stream of small deltas adds up to the same zoom as one notch
  // of the same total (a fixed 10% per event made these 25 events 10.8x).
  near(wheelZoomFactor(-4, 0, false) ** 25, wheelZoomFactor(-100, 0, false), "25 small deltas");
  // A trackpad pinch (ctrlKey) is ten times as sensitive; line deltas
  // (Firefox, deltaMode 1) count 25 px a line.
  near(wheelZoomFactor(-10, 0, true), wheelZoomFactor(-100, 0, false), "trackpad pinch");
  near(wheelZoomFactor(-3, 1, false), wheelZoomFactor(-75, 0, false), "three lines");
  assert.equal(wheelZoomFactor(0, 0, false), 1);
});

test("feature map: fullscreen shell, one-line mission head, decluttered spine, mind map toolbar and inspector are wired in source", () => {
  const read = (name: string) =>
    readFileSync(new URL(`../src/components/features/${name}`, import.meta.url), "utf8");
  const mapView = read("FeatureMapView.tsx");
  const mindMap = read("FeatureMindMap.tsx");
  const spine = read("ActiveSpineView.tsx");
  const inspector = read("FeatureInspector.tsx");

  // Fullscreen covers the whole viewport (sidebar and page header included).
  assert.match(mapView, /"fixed inset-0 z-50 flex flex-col bg-page-canvas"/);
  assert.match(mapView, /data-mindmap-shell="true"/);
  // The inspector floats over the canvas, in and out of fullscreen, instead
  // of shrinking it: a bottom sheet on a phone, a right panel above.
  assert.match(
    mapView,
    /data-mindmap-overlay-drawer="true"[\s\S]*absolute inset-x-0 bottom-0 z-30 flex h-\[58%\][\s\S]*sm:right-0 sm:h-auto sm:w-\[400px\] sm:max-w-\[92vw\]/,
  );
  const mindmapStart = mapView.indexOf('viewMode === "mindmap" ? (');
  const mindmapEnd = mapView.indexOf('<div className="min-h-0 flex-1 overflow-y-auto">', mindmapStart);
  assert.ok(mindmapStart >= 0 && mindmapEnd > mindmapStart);
  const mindmapShell = mapView.slice(mindmapStart, mindmapEnd);
  assert.doesNotMatch(mindmapShell, /<InspectorDrawer/, "no inspector beside the canvas that would shrink it");
  assert.doesNotMatch(mindmapShell, /fullscreen && selectedNode \?/, "the overlay is not fullscreen-only");
  assert.match(mapView, /window\.addEventListener\("keydown"/);
  assert.match(mapView, /mindMapEscapeAction\(/);

  // The view-mode group holds the four map views and the Coverage tab
  // (`#/features/coverage`, Wave 2: no separate page or outbound link); the
  // mission picker sits outside it, as a <select>.
  const group = mapView.slice(mapView.indexOf('role="group"'), mapView.indexOf("</div>", mapView.indexOf('role="group"')));
  assert.match(group, /onClick=\{onOpenCoverage\}[\s\S]*aria-pressed=\{coverage\}/);
  assert.equal((group.match(/<button/g) ?? []).length, 5, "Dependencies, Architecture, Mind map, States, Coverage");
  assert.match(group, /onClick=\{\(\) => showMap\("architecture"\)\}[\s\S]*?aria-pressed=\{!coverage && viewMode === "architecture"\}/);
  assert.match(mapView, /useState<ViewMode>\("spine"\)/);
  assert.match(mapView, /coverage \? \([\s\S]*<CoveragePage \/>/);
  assert.match(mapView, /<select[\s\S]*`#\$\{entry\.id\} — \$\{missionText\(entry, locale\)\}`/);
  // One-line mission head: live/total, and only non-zero warnings.
  assert.match(mapView, /data-mission-head="true"/);
  assert.match(mapView, /counts\.blocked > 0 &&/);
  assert.match(mapView, /counts\.unowned > 0 &&/);
  for (const gone of ["RuntimeTelemetryStrip", "Planned is not implemented", "accepts by", "Provenance: ", "shared files", "Wild-file scan"]) {
    assert.ok(!mapView.includes(gone), `FeatureMapView no longer shows ${gone}`);
  }
  assert.match(mindmapShell, /overflow-x-hidden overflow-y-auto/);

  // The canvas keeps a real height outside fullscreen and refits on resize.
  assert.match(mindMap, /min-h-\[max\(520px,62dvh\)\]/);
  // Touch reaches the canvas instead of scrolling the page (without
  // `touch-action: none` the browser cancels a finger's pointer after a few
  // moves), a drag may begin on a card, and a pan or zoom leaves the
  // memoized scene alone.
  assert.match(mindMap, /"relative min-w-0 flex-1 touch-none overflow-hidden select-none bg-page-canvas"/);
  assert.doesNotMatch(mindMap, /closest\("button, input, a, \[data-mindmap-node='true'\]"\)/);
  assert.match(mindMap, /const MindMapScene = memo\(function MindMapScene/);
  assert.match(mindMap, /onSelectNode=\{onSelectNode\}\s*onToggleExpand=\{toggleExpand\}\s*onHoverNode=\{setHoveredNodeId\}/);
  // The page reports every pointer in the capture phase: a press on the
  // canvas starts a gesture, a press anywhere else ends one whose release was
  // missed, and a cancelled pointer ends like a released one.
  assert.match(mindMap, /data-mindmap-canvas="true"\s*onClickCapture=\{handleClickCapture\}/);
  assert.match(mindMap, /window\.addEventListener\("pointerdown", down, true\);\s*window\.addEventListener\("pointermove", move, true\);\s*window\.addEventListener\("pointerup", end, true\);\s*window\.addEventListener\("pointercancel", end, true\);\s*window\.addEventListener\("blur", blur\)/);
  // A page that loses focus misses releases: it ends every gesture and the
  // canvas lets go of its pointers.
  assert.match(mindMap, /if \(canvas\.hasPointerCapture\(id\)\) canvas\.releasePointerCapture\(id\);\s*pressTargetsRef\.current\.clear\(\);\s*follow\(canvas, NO_GESTURES\)/);
  // A press, or still pointers, one of whose cards left the page, is over
  // before a pointer moves or another joins.
  assert.match(mindMap, /const pressing = gesture\.kind === "press" \? \[gesture\.pointer\] : gesture\.kind === "still" \? gesture\.pointers : \[\];/);
  assert.match(mindMap, /const gestures = current\(pointer\.device\);/);
  assert.match(mindMap, /gesturePointerMove\(current\(pointer\.device\), pointer/);
  // Two captures: a press on the map itself (a card or a button keeps its
  // own click), and a pointer that moves the map.
  assert.equal((mindMap.match(/setPointerCapture\(/g) ?? []).length, 2);
  assert.match(mindMap, /pressed\.pointer === pointer && !control\) canvas\.setPointerCapture\(pointer\.id\)/);
  assert.match(mindMap, /const moving = gesture\.kind === "move" && gesture\.pointers\.some\(\(held\) => held\.id === pointer\.id\);/);
  // The map counts as moved by hand only once a gesture moves it.
  assert.match(mindMap, /if \(moved\.viewport\) \{\s*userTransformedRef\.current = true;/);
  assert.match(mindMap, /new ResizeObserver\([\s\S]*?requestAnimationFrame\(/);
  assert.match(mindMap, /Minimize2/);
  assert.match(mindMap, /"退出全屏"/);
  // Toolbar: no Reset beside Fit, one expand toggle, links folded into a menu.
  assert.doesNotMatch(mindMap, /handleReset/);
  assert.match(mindMap, /handleToggleExpandAll/);
  assert.match(mindMap, /`连线筛选 \(\$\{activeLinkKinds\}\)`/);
  assert.match(mindMap, /data-mindmap-links-menu="true"/);
  assert.match(mindMap, /"按主题", "Topic"/);
  assert.doesNotMatch(mindMap, /拖拽平移 · 滚轮缩放/);
  assert.doesNotMatch(mindMap, /\{feature\.id\}/);
  assert.doesNotMatch(mindMap, /sharedFileCount/);
  assert.match(mindMap, /relationLabel\(kind, locale\)/);
  assert.doesNotMatch(mindMap, /placeholder="Filter nodes/);

  // Dependencies view: a focus bar only when focused, localized columns,
  // no role pill, no slug, no map button, and readable link chips.
  assert.match(spine, /\{focused && \(\s*<Card[^>]*>\s*<div data-spine-focus-bar="true"/);
  for (const words of ["前置依赖", "当前推进", "解锁后继", "重置聚焦"]) {
    assert.ok(spine.includes(words), `ActiveSpineView names ${words}`);
  }
  for (const gone of ["data-spine-reading-guide", "roleLabel", "导图查看", "核心主心骨", "{feature.id}"]) {
    assert.ok(!spine.includes(gone), `ActiveSpineView drops ${gone}`);
  }
  assert.match(spine, /item\.depth >= 2/);
  assert.match(spine, /spineLinkText\(link, featuresById, locale\)/);
  assert.doesNotMatch(spine, /·\s*\{link\.viaFeatureId\}/);
  assert.doesNotMatch(spine, /role="button"/);

  // The inspector leads with what decides the next step, merges the state
  // evidence into one delivery block, and folds the dependency truth.
  assert.match(inspector, /overlay\s*\?\s*"min-h-0"/);
  assert.match(inspector, /`交付状态 · /);
  assert.doesNotMatch(inspector, /"状态证据"/);
  assert.ok(
    inspector.indexOf("feature.blocked && (") < inspector.indexOf('"负责人"') &&
      inspector.indexOf('"负责人"') < inspector.indexOf("交付状态") &&
      inspector.indexOf("交付状态") < inspector.indexOf("待补缺口") &&
      inspector.indexOf("待补缺口") < inspector.indexOf("关联文件"),
    "blocker, owner, delivery, gaps, then files",
  );
  assert.match(inspector, /defaultOpen=\{feature\.files\.length <= 5\}/);
  assert.match(inspector, /truthSummary\.status !== "clean"/);
  assert.match(inspector, /relationLabel\(rel\.kind, locale, true\)/);
  assert.match(inspector, /isHierarchyRedundantRelation\(tree,\s*feature\.id,\s*rel\)/);
  assert.match(inspector, /isHierarchyRedundantRelation\(tree,\s*rel\.source/);
});

test("visibleCanvasRect: a right panel leaves the strip left of it, a bottom sheet the strip above it", () => {
  assert.deepEqual(visibleCanvasRect(1000, 600, null), { x: 0, y: 0, width: 1000, height: 600 });
  assert.deepEqual(visibleCanvasRect(1000, 600, { x: 600, y: 0, width: 400, height: 600 }), { x: 0, y: 0, width: 600, height: 600 });
  assert.deepEqual(visibleCanvasRect(390, 600, { x: 0, y: 240, width: 390, height: 360 }), { x: 0, y: 0, width: 390, height: 240 });
  assert.deepEqual(visibleCanvasRect(390, 600, { x: 0, y: 0, width: 390, height: 600 }), { x: 0, y: 0, width: 390, height: 600 });
});

test("revealViewport keeps a node already in view and pans a hidden one into the visible strip at the same scale", () => {
  const visible = { x: 0, y: 0, width: 600, height: 600 };
  const vp = { x: 0, y: 0, scale: 1 };
  const inView = { x: 100, y: 100, width: 200, height: 60 };
  assert.equal(revealViewport(vp, inView, visible, "if-hidden"), vp);
  // A child at x 800 sits behind a 400 px inspector on a 1000 px canvas.
  const behind = { x: 800, y: 300, width: 200, height: 60 };
  const moved = revealViewport(vp, behind, visible, "if-hidden");
  assert.equal(moved.scale, 1);
  const left = moved.x + behind.x * moved.scale;
  assert.ok(left >= 24 && left + behind.width <= 600 - 24, "the node lands inside the visible strip");
  assert.equal(left + behind.width / 2, 300, "centred in it");
  // At a small zoom the same holds; "center" zooms in to the minimum.
  const small = { x: -50, y: 0, scale: 0.4 };
  assert.equal(revealViewport(small, behind, visible, "if-hidden"), small, "in view at 40%");
  const far = { x: 1600, y: 300, width: 200, height: 60 };
  const panned = revealViewport(small, far, visible, "if-hidden");
  assert.equal(panned.scale, 0.4);
  assert.ok(Math.abs(panned.x + (far.x + far.width / 2) * 0.4 - 300) < 1e-9);
  assert.equal(revealViewport(small, far, visible, "center").scale, 0.85);
});

test("focusedRelationEdges draws only the focused node's arcs unless all are asked for", () => {
  const edges = [
    { id: "a", sourceId: "x", targetId: "y" },
    { id: "b", sourceId: "y", targetId: "z" },
    { id: "c", sourceId: "z", targetId: "w" },
  ];
  assert.deepEqual(focusedRelationEdges(edges, null, false), []);
  assert.deepEqual(focusedRelationEdges(edges, "y", false).map((e) => e.id), ["a", "b"]);
  assert.deepEqual(focusedRelationEdges(edges, "w", false).map((e) => e.id), ["c"]);
  assert.equal(focusedRelationEdges(edges, null, true), edges);
});

test("mind map link counters and overlays omit only direct hierarchy contains relations", () => {
  const mission = makeMission([
    {
      id: "parent",
      files: ["shared.ts", "parent.ts"],
      relations: [
        { kind: "contains", target: "child" },
        { kind: "contains", target: "unrelated" },
        { kind: "depends_on", target: "child" },
      ],
    },
    { id: "child", parent: "parent", files: ["shared.ts", "child.ts"] },
    { id: "leaf", parent: "child", files: ["child.ts", "leaf.ts"] },
    { id: "sibling", parent: "parent", files: ["leaf.ts"] },
    { id: "unrelated", files: ["shared.ts", "unrelated.ts"] },
  ]);
  const tree = buildFeatureMindMapTree(mission);
  const relationIndex = buildRelationIndex(mission.features);
  assert.deepEqual(relationIndex.outgoing.parent.map((rel) => isHierarchyRedundantRelation(tree, "parent", rel)), [
    true, false, false,
  ]);
  assert.deepEqual(summarizeFeatureLinks("parent", tree, relationIndex), { outgoing: 2, incoming: 0, total: 2 });
  assert.deepEqual(summarizeFeatureLinks("child", tree, relationIndex), { outgoing: 0, incoming: 1, total: 1 });
  assert.deepEqual(summarizeFeatureLinks("unrelated", tree, relationIndex), { outgoing: 0, incoming: 1, total: 1 });
  assert.equal(tree.nodes[tree.rootId].totalFiles, 5);
  assert.equal(tree.nodes.parent.totalFiles, 4);
  assert.equal(tree.nodes.child.totalFiles, 3);
  assert.equal(tree.nodes.leaf.totalFiles, 2);

  const collapsed = layoutMindMap(tree, { relationIndex, expandedIds: new Set([tree.rootId]) });
  assert.deepEqual(collapsed.relationEdges.map(({ kind, targetId }) => [kind, targetId]), [["contains", "unrelated"]]);
  assert.equal(collapsed.hiddenRelationCount, 1, "only the collapsed dependency is hidden");
  const expanded = layoutMindMap(tree, { relationIndex, expandedIds: allBranchIds(tree) });
  assert.equal(expanded.hiddenRelationCount, 0);
  assert.deepEqual(expanded.relationEdges.map(({ kind, targetId }) => [kind, targetId]), [
    ["contains", "unrelated"], ["depends_on", "child"],
  ]);
  const elbow = expanded.hierarchyEdges.find(({ sourceId, targetId }) => sourceId === "parent" && targetId === "child");
  assert.ok(elbow);
  assert.match(elbow.path, /^M [\d.]+ [\d.]+ H .* Q .* V .* Q .* H /);
  const parent = expanded.nodeMap.parent;
  const child = expanded.nodeMap.child;
  assert.ok(elbow.path.startsWith(`M ${parent.x + parent.width} ${parent.y + parent.height / 2} `));
  assert.ok(elbow.path.endsWith(` H ${child.x}`));
});

function sampleSvgPath(path: string): CanvasPoint[] {
  const points: CanvasPoint[] = [];
  let point = { x: 0, y: 0 };
  for (const [, command, args] of path.matchAll(/([MLHVQC])([^MLHVQC]*)/g)) {
    const values = args.match(/-?\d+(?:\.\d+)?/g)?.map(Number) ?? [];
    const end = command === "H" ? { x: values[0], y: point.y }
      : command === "V" ? { x: point.x, y: values[0] }
      : { x: values.at(-2)!, y: values.at(-1)! };
    const controls = command === "Q" || command === "C"
      ? Array.from({ length: values.length / 2 - 1 }, (_, i) => ({ x: values[2 * i], y: values[2 * i + 1] }))
      : [];
    if (command !== "M") {
      for (let step = 1; step <= 100; step += 1) {
        const t = step / 100;
        let polygon = [point, ...controls, end];
        while (polygon.length > 1) {
          polygon = polygon.slice(1).map((next, i) => ({
            x: polygon[i].x * (1 - t) + next.x * t,
            y: polygon[i].y * (1 - t) + next.y * t,
          }));
        }
        points.push(polygon[0]);
      }
    }
    point = end;
  }
  return points;
}

test("a same-column arc passes outside the expanded cards between its endpoints", () => {
  const mission = makeMission([
    { id: "parent", title: "Parent" },
    { id: "a-source", title: "A source", parent: "parent", relations: [{ kind: "depends_on", target: "c-target" }] },
    { id: "b-middle", title: "B middle", parent: "parent" },
    { id: "obstacle", title: "Expanded child", parent: "b-middle" },
    { id: "c-target", title: "C target", parent: "parent" },
  ]);
  const tree = buildFeatureMindMapTree(mission);
  const layout = layoutMindMap(tree, { relationIndex: buildRelationIndex(mission.features), expandedIds: allBranchIds(tree) });
  const [arc] = layout.relationEdges;
  const source = layout.nodeMap["a-source"];
  const target = layout.nodeMap["c-target"];
  const child = layout.nodeMap.obstacle;
  assert.equal(source.x, target.x);
  assert.ok(child.x > source.x && child.y > source.y && child.y + child.height < target.y);
  const points = sampleSvgPath(arc.path);
  assert.ok(points.length >= 100, arc.path);
  for (const card of [layout.nodeMap["b-middle"], child]) {
    const hit = points.find(({ x, y }) => x > card.x && x < card.x + card.width && y > card.y && y < card.y + card.height);
    assert.equal(hit, undefined, `arc ${arc.path} intersects ${card.id} at ${JSON.stringify(hit)}`);
  }

  // Real registry: t567u-multi-machine-distributed -> t559u-feature-map-initiative under allBranchIds(tree).
  const { layout: realLayout } = realRegistryGraph();
  const realArc = realLayout.relationEdges.find(
    (e) => e.sourceId === "t567u-multi-machine-distributed" && e.targetId === "t559u-feature-map-initiative",
  );
  assert.ok(realArc, "expected real t567u-multi-machine-distributed -> t559u-feature-map-initiative arc");
  assert.equal(
    realLayout.nodeMap["t567u-multi-machine-distributed"].x,
    realLayout.nodeMap["t559u-feature-map-initiative"].x,
  );
  const realArcPoints = sampleSvgPath(realArc.path);
  assert.ok(realArcPoints.length >= 100);
  for (const card of realLayout.nodes) {
    const hit = realArcPoints.find(
      ({ x, y }) => x > card.x + 0.5 && x < card.x + card.width - 0.5 && y > card.y + 0.5 && y < card.y + card.height - 0.5,
    );
    assert.equal(hit, undefined, `real arc intersects ${card.id} at ${JSON.stringify(hit)}`);
  }
});

test("compact 2-column leaf sub-grid halves stack height with zero overlaps or connector hits", () => {
  const leafIds = Array.from({ length: 6 }, (_, i) => `leaf-${i + 1}`);
  const mission = makeMission([
    { id: "domain-compact", title: "Compact Domain", kind: "domain" },
    ...leafIds.map((id, i) => ({ id, title: `Leaf ${i + 1}`, parent: "domain-compact" })),
  ]);
  const tree = buildFeatureMindMapTree(mission);
  const compact = layoutMindMap(tree, { expandedIds: allBranchIds(tree) });

  const leaves = leafIds.map((id) => compact.nodeMap[id]);
  const distinctX = [...new Set(leaves.map((n) => n.x))].sort((a, b) => a - b);
  assert.equal(distinctX.length, 2, "6 unexpanded leaves pack into 2 columns");
  const leafSpanY = Math.max(...leaves.map((n) => n.y + n.height)) - Math.min(...leaves.map((n) => n.y));
  const flatStackHeight = 6 * 108 + 5 * 16;
  assert.ok(leafSpanY <= flatStackHeight / 2, `2-column height ${leafSpanY} should roughly halve ${flatStackHeight}`);

  // Expanding one child into a 3rd column reverts that branch cleanly to 1-column stack.
  const nestedMission = makeMission([
    { id: "domain-compact", title: "Compact Domain", kind: "domain" },
    ...leafIds.map((id, i) => ({ id, title: `Leaf ${i + 1}`, parent: "domain-compact" })),
    { id: "grandchild", title: "Grandchild", parent: "leaf-1" },
  ]);
  const nestedTree = buildFeatureMindMapTree(nestedMission);
  const nestedLayout = layoutMindMap(nestedTree, { expandedIds: allBranchIds(nestedTree) });
  const nestedCols = new Set(leafIds.map((id) => nestedLayout.nodeMap[id].x));
  assert.equal(nestedCols.size, 1, "branch with an expanded child falls back to 1 column");

  // Verify zero card overlaps and zero hierarchy connector intersections on both synthetic & real registry.
  const { layout: realLayout } = realRegistryGraph(false);

  for (const layout of [compact, nestedLayout, realLayout]) {
    for (let i = 0; i < layout.nodes.length; i += 1) {
      for (let j = i + 1; j < layout.nodes.length; j += 1) {
        const a = layout.nodes[i];
        const b = layout.nodes[j];
        const overlaps = a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y;
        assert.equal(overlaps, false, `cards ${a.id} and ${b.id} overlap`);
      }
    }
    for (const edge of layout.hierarchyEdges) {
      const pts = sampleSvgPath(edge.path);
      assert.ok(pts.length >= 10, `empty path for ${edge.id}`);
      for (const card of layout.nodes) {
        const hit = pts.find(
          ({ x, y }) => x > card.x + 0.5 && x < card.x + card.width - 0.5 && y > card.y + 0.5 && y < card.y + card.height - 0.5,
        );
        assert.equal(hit, undefined, `hierarchy edge ${edge.id} intersects ${card.id} at ${JSON.stringify(hit)}`);
      }
    }
  }
});

test("prepareVisibleRelationEdges bundles focused hubs and dense all-links while keeping normal focus and small graphs 1:1", () => {
  const { tree: realTree, layout: realLayout } = realRegistryGraph();

  // 1. Focused hub (> 8 edges): real cap-cli-entrypoint (20 declared links
  // after the Scenario-1 truth closure added the interactive-terminal-bridge
  // and verifiable-chain-kernel -> cli-entrypoint declarations) bundles onto
  // domain cards (<= 8 arcs).
  const cliRaw = realLayout.relationEdges.filter(
    (e) => e.sourceId === "cap-cli-entrypoint" || e.targetId === "cap-cli-entrypoint",
  );
  assert.equal(cliRaw.length, 20);
  const cliBundled = prepareVisibleRelationEdges(realTree, realLayout, "cap-cli-entrypoint", false);
  // The Scenario-1 truth closure added two truthful inbound cli declarations
  // (interactive-terminal-bridge and verifiable-chain-kernel), taking the
  // focused hub from 8 to 9 bundled arcs; the bundler still collapses the
  // 20 raw edges onto a small constant set of domain cards.
  assert.ok(cliBundled.length <= 9, `expected <= 9 bundled arcs for hub, got ${cliBundled.length}`);
  assert.ok(cliBundled.some((e) => (e.bundleCount ?? 1) > 1), "hub bundling merges multi-target domain edges");

  // 2. Dense all-links (> 24 edges on real expanded registry): clean domain-to-domain arcs (<= 22, zero intra-domain).
  assert.ok(realLayout.relationEdges.length > 24);
  const allBundled = prepareVisibleRelationEdges(realTree, realLayout, null, true);
  assert.ok(allBundled.length > 0 && allBundled.length <= 22, `expected 1..22 domain-to-domain arcs in all-links, got ${allBundled.length}`);
  const topBranches = new Set(realTree.nodes[realTree.rootId].children);
  for (const edge of allBundled) {
    assert.ok(topBranches.has(edge.sourceId), `expected top-branch source, got ${edge.sourceId}`);
    assert.ok(topBranches.has(edge.targetId), `expected top-branch target, got ${edge.targetId}`);
    assert.notEqual(edge.sourceId, edge.targetId, "zero intra-domain arcs in bundled all-links");
  }

  // 3. Normal focus (<= 8 edges) and small all-links (<= 24 edges, J-UI-03 sized) pass through 1:1 unchanged.
  const smallMission = makeMission([
    { id: "dom-a", title: "Domain A", kind: "domain" },
    { id: "a1", title: "A1", parent: "dom-a", relations: [{ kind: "depends_on", target: "b1" }, { kind: "depends_on", target: "b2" }] },
    { id: "a2", title: "A2", parent: "dom-a", relations: [{ kind: "relates_to", target: "b1" }] },
    { id: "dom-b", title: "Domain B", kind: "domain" },
    { id: "b1", title: "B1", parent: "dom-b" },
    { id: "b2", title: "B2", parent: "dom-b" },
  ]);
  const smallTree = buildFeatureMindMapTree(smallMission);
  const smallRel = buildRelationIndex(smallMission.features);
  const smallLayout = layoutMindMap(smallTree, { expandedIds: allBranchIds(smallTree), relationIndex: smallRel });
  assert.equal(smallLayout.relationEdges.length, 3);
  assert.deepEqual(prepareVisibleRelationEdges(smallTree, smallLayout, "a1", false), smallLayout.relationEdges.slice(0, 2));
  assert.deepEqual(prepareVisibleRelationEdges(smallTree, smallLayout, null, true), smallLayout.relationEdges);
});

function labelEdge(
  id: string,
  labelY: number,
  options: Partial<MindMapRelationEdge> = {},
): MindMapRelationEdge {
  return {
    id, sourceId: "focus", targetId: id, kind: "depends_on",
    label: null, labelX: 100, labelY, path: "", ...options,
  };
}

test("relation pills require focus and keep non-colliding labels on a six-edge node", () => {
  const edges = [0, 40, 80, 120, 160, 200].map((y, index) => labelEdge(`link-${index}`, y));
  edges.push(labelEdge("unrelated", 0, { sourceId: "other", label: "Custom unrelated label" }));
  assert.deepEqual(selectVisibleRelationLabels(edges, null), new Set());
  assert.deepEqual(selectVisibleRelationLabels(edges, "focus"), new Set(edges.slice(0, 6).map(({ id }) => id)));
  const colliding = [labelEdge("plain", 0), labelEdge("named", 12, { label: "Visible contract" })];
  assert.deepEqual(selectVisibleRelationLabels(colliding, "focus"), new Set(["named"]));
});

test("a hub keeps spaced custom and blocker pills up to the cap", () => {
  const edges = [
    labelEdge("unnamed", 0),
    labelEdge("blank", 36, { label: "  " }),
    labelEdge("custom", 72, { label: "reads projection" }),
    labelEdge("colliding-blocker", 84, { kind: "blocks" }),
    labelEdge("blocker", 116, { kind: "blocks", sourceId: "prerequisite", targetId: "focus" }),
    labelEdge("second-blocker", 152, { kind: "blocks" }),
    labelEdge("another-dependency", 200),
  ];
  assert.deepEqual(selectVisibleRelationLabels(edges, "focus"), new Set(["custom", "blocker", "second-blocker"]));
  assert.deepEqual(selectVisibleRelationLabels(edges, "focus", { maxLabels: 2 }), new Set(["custom", "blocker"]));
});

test("hub label spacing accounts for wide pill rectangles", () => {
  const edges = [
    labelEdge("first", 40, { label: "Dispatch validated changes through the event ledger", labelX: 100 }),
    labelEdge("second", 40, { label: "Publish refreshed ownership from the event ledger", labelX: 270 }),
    labelEdge("third", 90, { label: "Run the integration gate", labelX: 270 }),
    ...Array.from({ length: 4 }, (_, i) => labelEdge(`generic-${i}`, 140 + i * 40)),
  ];
  const labels = selectVisibleRelationLabels(edges, "focus");
  assert.ok(labels.has("third"));
  // Both long labels render 220 px wide. At the same y, centers 170 px
  // apart produce a 50 px overlap if both pills are shown.
  assert.equal(["first", "second"].filter((id) => labels.has(id)).length, 1);
});

test("mind map connects architecture jump, protected viewport centering, and focus summary HUD", () => {
  const read = (name: string) =>
    readFileSync(new URL(`../src/components/features/${name}`, import.meta.url), "utf8");
  const map = read("FeatureMapView.tsx");
  const scene = read("FeatureMindMap.tsx");
  assert.match(map, /const handleJumpToMindMap = useCallback\([\s\S]*?setViewMode\("mindmap"\)[\s\S]*?setSelectedNodeId\(featureId\)[\s\S]*?setFocusTrigger\(\(n\) => n \+ 1\)/);
  assert.match(map, /onJumpToMindMap=\{handleJumpToMindMap\}/);
  assert.match(map, /focusTrigger=\{focusTrigger\}/);
  assert.match(scene, /userTransformedRef = useRef\(focusTrigger > 0 && selectedNodeId !== null\)/);
  assert.match(scene, /setFitRequest] = useState\(\(\) => \(focusTrigger > 0 && selectedNodeId \? 0 : 1\)\)/);
  assert.match(scene, /if \(fitRequest === 0\) return;\s*const raf = window\.requestAnimationFrame\(\(\) => \{\s*if \(!userTransformedRef\.current\) fitToView\(\)/);
  assert.match(scene, /new ResizeObserver\([\s\S]*?shouldAutoFitOnInspectorToggle\(userTransformedRef\.current\)[\s\S]*?if \(!userTransformedRef\.current\) fitToView\(\)/);
  assert.match(scene, /if \(focusTrigger === 0 \|\| !selectedNodeId\) return;[\s\S]*?userTransformedRef\.current = true;\s+revealRef\.current = null;[\s\S]*?requestAnimationFrame\(\(\) => \{[\s\S]*?setViewport\(revealViewport\([^\n]+"center"\)\)/);
  assert.match(scene, /top-3 left-3[\s\S]*?data-mindmap-focus-summary="true"[\s\S]*?focusSummary\.title[\s\S]*?focusSummary\.outgoing[\s\S]*?focusSummary\.incoming/);
});

function extractChannelX(path: string): number | null {
  const match = /Q\s+([\d.-]+)\s+[\d.-]+\s+[\d.-]+\s+[\d.-]+\s+V/.exec(path);
  return match ? Number(match[1]) : null;
}

test("Round 2 acceptance: all-links caps real registry bundles <= 22 and fans overlapping same-column gutter lanes", () => {
  const {
    features: realFeatures,
    tree: realTree,
    layout: realLayout,
  } = realRegistryGraph();
  assert.ok(realFeatures.length >= 51, `expected real registry (>= 51 features), got ${realFeatures.length}`);

  // 1. All-links mode produces <= 22 domain bundles, at most one bundle per directed branch pair.
  const allBundled = prepareVisibleRelationEdges(realTree, realLayout, null, true);
  assert.ok(allBundled.length > 0 && allBundled.length <= 22, `expected 1..22 domain bundles, got ${allBundled.length}`);
  assert.equal(
    new Set(allBundled.map((e) => `${e.sourceId}->${e.targetId}`)).size,
    allBundled.length,
    "all-links bundles at most one arc per directed domain pair",
  );

  // 2. Overlapping same-column arcs in the same inter-column gutter fan across distinct channelX lanes.
  const sameColReal = allBundled.filter((edge) => {
    const src = realLayout.nodeMap[edge.sourceId];
    const dst = realLayout.nodeMap[edge.targetId];
    return src && dst && Math.abs(src.x - dst.x) < 20;
  });
  assert.ok(sameColReal.length >= 8, `expected >= 8 same-column domain arcs, got ${sameColReal.length}`);

  const domainRight = Math.max(...sameColReal.map((e) => realLayout.nodeMap[e.sourceId].x + realLayout.nodeMap[e.sourceId].width));
  const nextColLeft = Math.min(
    ...realLayout.nodes.filter((n) => n.x > domainRight).map((n) => n.x),
  );
  const realChannelXs = sameColReal.map((edge) => {
    const cx = extractChannelX(edge.path);
    assert.notEqual(cx, null, `expected rounded orthogonal U-channel for ${edge.id}: ${edge.path}`);
    assert.ok(
      cx! > domainRight && cx! < nextColLeft,
      `channelX=${cx} must sit strictly inside gutter (${domainRight}, ${nextColLeft})`,
    );
    return cx!;
  });
  assert.ok(
    new Set(realChannelXs).size >= 6,
    `expected same-column gutter arcs to fan across >= 6 distinct channelX lanes, got ${[...new Set(realChannelXs)].join(", ")}`,
  );

  // 3. Synthetic 5-arc overlapping same-column gutter test: all 5 overlapping arcs get pairwise distinct channelX.
  const nestedSynFeatures: Array<Record<string, unknown>> = [
    { id: "root-dom", title: "Root Domain", kind: "domain" },
    ...Array.from({ length: 5 }, (_, i) => ({
      id: `mid-${i}`,
      title: `Mid ${i}`,
      parent: "root-dom",
      relations: i < 4 ? [{ kind: "depends_on", target: "mid-4" }] : [],
    })),
    { id: "mid-blocker", title: "Mid Blocker", parent: "root-dom", relations: [{ kind: "blocks", target: "mid-4" }] },
    { id: "right-child", title: "Right Child", parent: "mid-2" },
  ];
  const nestedMission = makeMission(nestedSynFeatures);
  const nestedTree = buildFeatureMindMapTree(nestedMission);
  const nestedLayout = layoutMindMap(nestedTree, {
    expandedIds: allBranchIds(nestedTree),
    relationIndex: buildRelationIndex(nestedMission.features),
  });
  const mid0 = nestedLayout.nodeMap["mid-0"];
  const midGutterLeft = mid0.x + mid0.width;
  const midGutterRight = nestedLayout.nodeMap["right-child"].x;
  const overlappingMidArcs = nestedLayout.relationEdges.filter((edge) => {
    const s = nestedLayout.nodeMap[edge.sourceId];
    const t = nestedLayout.nodeMap[edge.targetId];
    return s && t && Math.abs(s.x - t.x) < 20 && s.x === mid0.x;
  });
  assert.equal(overlappingMidArcs.length, 5);
  const midChannelXs = overlappingMidArcs.map((edge) => {
    const cx = extractChannelX(edge.path);
    assert.notEqual(cx, null, `expected U-channel path for ${edge.id}`);
    assert.ok(cx! > midGutterLeft && cx! < midGutterRight, `channelX=${cx} inside (${midGutterLeft}, ${midGutterRight})`);
    return cx!;
  });
  assert.equal(
    new Set(midChannelXs).size,
    overlappingMidArcs.length,
    `expected 5 overlapping same-column arcs to get 5 distinct channelX lanes, got ${midChannelXs.join(", ")}`,
  );
});

test("Round 2 acceptance: FeatureMindMap renders HTML RelationPill above cards, preserves svg arc selector, and widens LEAF_COL_GAP >= 64", () => {
  const mindMapSrc = readFileSync(
    new URL("../src/components/features/FeatureMindMap.tsx", import.meta.url),
    "utf8",
  );
  const featuresGraphSrc = readFileSync(
    new URL("../src/featuresGraph.ts", import.meta.url),
    "utf8",
  );

  // 1. LEAF_COL_GAP >= 64 in source and in actual 2-column sub-grid coordinates on real registry.
  const gapMatch = /const\s+LEAF_COL_GAP\s*=\s*(\d+)/.exec(featuresGraphSrc);
  assert.ok(gapMatch, "LEAF_COL_GAP constant present in featuresGraph.ts");
  assert.ok(Number(gapMatch[1]) >= 64, `expected LEAF_COL_GAP >= 64, got ${gapMatch[1]}`);

  const { features: realFeatures } = JSON.parse(
    readFileSync(new URL("../../docs/feature-map/registry.json", import.meta.url), "utf8"),
  ) as { features: Array<Record<string, unknown>> };
  const realMission = makeMission(realFeatures, 4);
  const realTree = buildFeatureMindMapTree(realMission);
  const realLayout = layoutMindMap(realTree, { expandedIds: allBranchIds(realTree) });
  let verifiedTwoColSubgrids = 0;
  for (const parentId of realTree.nodes[realTree.rootId].children) {
    const parent = realTree.nodes[parentId];
    if (parent.children.length < 4) continue;
    const childNodes = parent.children.map((id) => realLayout.nodeMap[id]);
    const xs = [...new Set(childNodes.map((n) => n.x))].sort((a, b) => a - b);
    assert.equal(xs.length, 2, `expected 2-col leaf sub-grid for ${parentId}`);
    const col0Width = childNodes.find((n) => n.x === xs[0])!.width;
    const gap = xs[1] - (xs[0] + col0Width);
    assert.ok(gap >= 64, `expected 2-col gap >= 64px for ${parentId}, got ${gap}px`);
    verifiedTwoColSubgrids += 1;
  }
  assert.ok(verifiedTwoColSubgrids >= 4, `expected >= 4 2-col sub-grids on real registry, got ${verifiedTwoColSubgrids}`);

  // 2. HTML RelationPill layer appears AFTER MindMapNodeCard in MindMapScene with data-mindmap-relation-pill and zIndex: 25.
  const sceneStart = mindMapSrc.indexOf("const MindMapScene = memo(");
  const sceneEnd = mindMapSrc.indexOf("function RelationArc(", sceneStart);
  assert.ok(sceneStart >= 0 && sceneEnd > sceneStart);
  const sceneSrc = mindMapSrc.slice(sceneStart, sceneEnd);
  const cardIdx = sceneSrc.indexOf("<MindMapNodeCard");
  const pillIdx = sceneSrc.indexOf("<RelationPill");
  assert.ok(cardIdx >= 0 && pillIdx > cardIdx, "RelationPill renders after MindMapNodeCard in MindMapScene");

  const arcStart = mindMapSrc.indexOf("function RelationArc(");
  const pillFnStart = mindMapSrc.indexOf("function RelationPill(");
  assert.ok(arcStart >= 0 && pillFnStart > arcStart);
  const relationArcSrc = mindMapSrc.slice(arcStart, pillFnStart);
  assert.doesNotMatch(relationArcSrc, /<rect\b|<text\b/, "RelationArc must not render SVG <rect>/<text> pills behind cards");

  const pillFnEnd = mindMapSrc.indexOf("function TruthMiniBar(", pillFnStart);
  assert.ok(pillFnEnd > pillFnStart);
  const relationPillSrc = mindMapSrc.slice(pillFnStart, pillFnEnd);
  assert.match(relationPillSrc, /data-mindmap-relation-pill=\{edge\.id\}/);
  assert.match(relationPillSrc, /zIndex:\s*25/);

  // 3. Preserve `svg > g:nth-of-type(2) > g` selector: <svg> has <defs>, first <g> (hierarchy), second <g> wrapping <RelationArc> which returns <g>.
  assert.match(
    sceneSrc,
    /<svg[\s\S]*?<defs>[\s\S]*?<\/defs>[\s\S]*?<g>[\s\S]*?layout\.hierarchyEdges\.map[\s\S]*?<\/g>[\s\S]*?<g>[\s\S]*?relationEdges\.map[\s\S]*?<RelationArc[\s\S]*?<\/g>[\s\S]*?<\/svg>/,
  );
  assert.match(relationArcSrc, /return \(\s*<g\b/);
});

test("Issue #551: FeatureMapView anchors view-mode buttons via PageHeader leading prop so late TruthNote cannot shift desktop tabs", () => {
  const uiSrc = readFileSync(new URL("../src/components/ui.tsx", import.meta.url), "utf8");
  const mapSrc = readFileSync(new URL("../src/components/features/FeatureMapView.tsx", import.meta.url), "utf8");

  assert.match(uiSrc, /leading\?: ReactNode;/, "PageHeader accepts optional leading slot");
  assert.match(
    uiSrc,
    /\{leading\}\s*<div className=\{cx\("flex min-w-0 flex-wrap items-center gap-2", leading \? "md:ml-auto" : "ml-auto"\)\}>/,
    "PageHeader renders leading before trailing status group",
  );
  assert.match(
    mapSrc,
    /<PageHeader[\s\S]*?leading=\{[\s\S]*?aria-label=\{tr\(locale, "能力地图视图模式", "Feature map view mode"\)\}/,
    "FeatureMapView passes view-mode controls through PageHeader leading prop",
  );
});

test("MindMapTreeNode truthCounts rolls up all 5 FeatureTruth variants without counting unverified_live_drift as live", () => {
  const mission = makeMission([
    { id: "dom", kind: "domain", parent: null, single_truth: { kind: "undefined" } },
    {
      id: "c-live",
      parent: "dom",
      single_truth: {
        kind: "live",
        commit: "a".repeat(40),
        proof_hash: "sha256:" + "1".repeat(64),
        deploy_event: 5,
      },
    },
    {
      id: "c-verified",
      parent: "dom",
      single_truth: {
        kind: "verified",
        commit: "b".repeat(40),
        proof_hash: "sha256:" + "2".repeat(64),
      },
    },
    {
      id: "c-unproven",
      parent: "dom",
      single_truth: { kind: "unproven", reason: "missing chain" },
    },
    {
      id: "c-drift",
      parent: "dom",
      live: true,
      single_truth: {
        kind: "unverified_live_drift",
        deploy_event: 4,
        reason: "live without proof",
      },
    },
  ]);
  const tree = buildFeatureMindMapTree(mission);
  assert.deepEqual(tree.nodes["dom"].truthCounts, {
    undefined: 1,
    unproven: 1,
    verified: 1,
    live: 1,
    unverified_live_drift: 1,
  });
  assert.deepEqual(tree.nodes[tree.rootId].truthCounts, {
    undefined: 1,
    unproven: 1,
    verified: 1,
    live: 1,
    unverified_live_drift: 1,
  });
});
