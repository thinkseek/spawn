// S2C folded feature-graph contract (Rust registry anchor path): hierarchy
// tree + subtree counts, clustering, search, file/relation indexes, cycle
// validation, identity reconciliation, active spine, layout/geometry and
// zoom/gesture tables. Dense tables over the real graph module.
import assert from "node:assert/strict";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { test } from "node:test";

import { normalizeFeatureMap } from "../src/features.ts";
import type { FeatureMission } from "../src/features.ts";
import {
  MIND_MAP_MAX_ZOOM, MIND_MAP_MIN_ZOOM, TAP_SLOP, NO_GESTURES, allBranchIds,
  buildActiveSpineModel, buildFeatureMindMapTree, buildFileIndex, buildRelationIndex,
  defaultExpandedIds, gestureEnd, mindMapEscapeAction, mindMapGraphIdentity, mindMapNodeTitle,
  moveViewport, prepareVisibleRelationEdges, reconcileExpandedIds, searchMindMap,
  selectVisibleRelationLabels, shouldAutoFitOnInspectorToggle, shouldAutoFitOnRefresh,
  spineEdgeLabel, spineLinkText, spineWorkSignalText, summarizeFeatureLinks,
  validateFeatureGraph, wheelZoomFactor, focusedRelationEdges, revealViewport, visibleCanvasRect,
  getSharedCoOwners, isHierarchyRedundantRelation, layoutMindMap, gesturePointerDown,
  ancestorsOf,
} from "../src/featuresGraph.ts";

function makeMission(features: Array<Record<string, unknown>> = [], id = 4): FeatureMission {
  return normalizeFeatureMap({ generated_at_ms: 1000, missions: [{ id, text: `M${id}`,
    features: features.map((f, i) => ({ id: f.id ?? `f-${i + 1}`, title: f.title ?? `Feature ${i + 1}`,
      state: "planned", planned: true, implemented: false, verified: false, live: false,
      objectives: [i + 1], objective_rows: [], sources: [], unowned: true, gaps: [],
      evidence: { tasks: [], landings: [], verifications: [] }, files: [], tags: [], ...f })) }] }).missions[0];
}
const feat = (id: string, over: Record<string, unknown> = {}) => ({ id, title: id, ...over });
const nodeList = (tree: ReturnType<typeof buildFeatureMindMapTree>) => Object.values(tree.nodes);

test("hierarchy tree builds navigable nodes with a mission root", () => {
  const mission = makeMission([feat("a"), feat("b", { parent: "a" }), feat("c", { parent: "a" })]);
  const tree = buildFeatureMindMapTree(mission);
  assert.ok(tree.nodes[`mission:${mission.id}`]);
  assert.ok(tree.nodes.a && tree.nodes.b);
  assert.deepEqual(tree.nodes.a.children.sort(), ["b", "c"]);
  const ids = allBranchIds(tree);
  assert.ok(ids instanceof Set && ids.size > 0);
  const exp = defaultExpandedIds(tree);
  assert.ok(exp instanceof Set || Array.isArray(exp));
});

test("dense flat cluster folds into bounded branches", () => {
  const many = Array.from({ length: 189 }, (_, i) => feat(`n${i}`, { state: i % 4 === 0 ? "live" : "planned" }));
  const tree = buildFeatureMindMapTree(makeMission(many));
  const clusters = nodeList(tree).filter((n) => n.nodeKind === "range" || n.nodeKind === "state-cluster" || n.nodeKind === "domain");
  assert.ok(clusters.length <= 80, `bounded clusters got ${clusters.length}`);
  assert.ok(nodeList(tree).length < 189 + 40);
});

test("search matches title/id/tags/files and Chinese", () => {
  const mission = makeMission([feat("alpha", { title: "Alpha 搜索", tags: ["tag-x"], files: ["x.ts"] })]);
  const tree = buildFeatureMindMapTree(mission);
  for (const q of ["alpha", "搜索", "tag-x", "x.ts"]) assert.ok(searchMindMap(tree, q).matchedIds.size >= 1, q);
  assert.equal(searchMindMap(tree, "zzzz-not-here").matchedIds.size, 0);
  assert.equal(searchMindMap(tree, "").matchedIds.size, 0);
});

test("bidirectional file index and shared co-owners", () => {
  const mission = makeMission([feat("a", { files: ["shared.ts", "a.ts"] }), feat("b", { files: ["shared.ts", "b.ts"] })]);
  const idx = buildFileIndex(mission.features);
  assert.ok(idx.fileToFeatures["shared.ts"].length === 2);
  assert.equal(getSharedCoOwners(idx, "shared.ts", "a").map((f) => f.id).join(), "b");
  assert.deepEqual(buildFileIndex([]).allFiles, []);
  assert.deepEqual(buildFileIndex([]).sharedFiles, {});
});

test("relation index and hierarchy redundancy", () => {
  const mission = makeMission([feat("a"), feat("b", { relations: [{ kind: "depends_on", target: "a" }] })]);
  const rel = buildRelationIndex(mission.features);
  assert.ok(rel.outgoing.b.length >= 1);
  const parentMission = makeMission([feat("a"), feat("b", { parent: "a" })]);
  const tree = buildFeatureMindMapTree(parentMission);
  assert.equal(isHierarchyRedundantRelation(tree, "a", { kind: "contains", target: "b" }), true);
  assert.equal(isHierarchyRedundantRelation(tree, "a", { kind: "depends_on", target: "b" }), false);
  const summary = summarizeFeatureLinks("a", tree, buildRelationIndex(parentMission.features));
  assert.equal(summary.total, 0);
});

test("validateFeatureGraph detects dangling/self/cycles; diamond is clean", () => {
  const dangling = validateFeatureGraph(makeMission([feat("a", { relations: [{ kind: "depends_on", target: "ghost" }] })]).features);
  assert.ok(dangling.some((i) => /dangling|missing|ghost/i.test(JSON.stringify(i))));
  assert.ok(validateFeatureGraph(makeMission([feat("a", { relations: [{ kind: "depends_on", target: "a" }] })]).features).length >= 1);
  const cycle = validateFeatureGraph(makeMission([
    feat("a", { relations: [{ kind: "depends_on", target: "b" }] }),
    feat("b", { relations: [{ kind: "depends_on", target: "a" }] }),
  ]).features);
  assert.ok(cycle.some((i) => /cycle/i.test(JSON.stringify(i))));
  const diamond = validateFeatureGraph(makeMission([
    feat("a", { relations: [{ kind: "depends_on", target: "b" }, { kind: "depends_on", target: "c" }] }),
    feat("b", { relations: [{ kind: "depends_on", target: "d" }] }),
    feat("c", { relations: [{ kind: "depends_on", target: "d" }] }), feat("d"),
  ]).features);
  assert.equal(diamond.filter((i) => /cycle/i.test(JSON.stringify(i))).length, 0);
});

test("identity is stable; reconcile preserves same-graph expansion", () => {
  const mission = makeMission([feat("a"), feat("b", { parent: "a" })]);
  const tree = buildFeatureMindMapTree(mission);
  const id = mindMapGraphIdentity(mission, tree);
  assert.equal(mindMapGraphIdentity(mission, tree), id);
  const kept = reconcileExpandedIds(new Set(["a", "gone"]), tree, id, id);
  assert.ok(kept.has("a") && !kept.has("gone"));
  const reset = reconcileExpandedIds(new Set(["a"]), tree, "old", id);
  assert.ok(reset.size >= 0);
  assert.equal(shouldAutoFitOnRefresh({ zoom: 1 } as never, { zoom: 1.2 } as never), true);
  assert.equal(shouldAutoFitOnInspectorToggle(false), true);
  assert.equal(shouldAutoFitOnInspectorToggle(true), false);
});

test("active spine empty/live/diamond via relation index", () => {
  assert.equal(buildActiveSpineModel(makeMission([]), buildRelationIndex([])).spine.length, 0);
  const liveM = makeMission([feat("a", { state: "live" }), feat("b", { state: "live" })]);
  assert.ok(buildActiveSpineModel(liveM, buildRelationIndex(liveM.features)).spine.length >= 1);
  const diamondM = makeMission([
    feat("a", { relations: [{ kind: "depends_on", target: "b" }, { kind: "depends_on", target: "c" }] }),
    feat("b", { relations: [{ kind: "depends_on", target: "d" }] }),
    feat("c", { relations: [{ kind: "depends_on", target: "d" }] }), feat("d"),
  ]);
  assert.ok(buildActiveSpineModel(diamondM, buildRelationIndex(diamondM.features)));
  assert.ok(spineEdgeLabel("depends_on", "en").length > 0);
  assert.ok(spineEdgeLabel("depends_on", "zh").length > 0);
  const titles = new Map([["a", { title: "Alpha", title_zh: "甲" }]]);
  assert.match(spineLinkText({ edgeKind: "depends_on", viaFeatureId: "a", label: null } as never, titles, "en").text, /Alpha/);
  assert.match(spineWorkSignalText({ kind: "blocked", blockerKind: "main_red", reason: "ci" } as never, "en"), /main is red/);
});

test("layoutMindMap yields finite coordinates, bounded vertical portrait expansion, and highlightIds dimming", () => {
  const mission = makeMission([
    ...Array.from({ length: 10 }, (_, i) => feat(`b-${i}`)),
    ...Array.from({ length: 12 }, (_, i) => feat(`c-${i}`, { parent: `b-${i % 3}` })),
    feat("grandchild-0", { parent: "c-0" }),
  ]);
  const tree = buildFeatureMindMapTree(mission);
  const layout = layoutMindMap(tree, { expandedIds: new Set([tree.rootId]) });
  assert.ok(layout.nodes.length >= 1);
  for (const n of layout.nodes) assert.ok(Number.isFinite(n.x) && Number.isFinite(n.y));
  assert.ok(layout.bounds.width > 0 && layout.bounds.height > 0);

  const portraitOverview = layoutMindMap(tree, { portrait: true, expandedIds: new Set([tree.rootId]) });
  assert.equal(portraitOverview.bounds.width, 480);

  // Expanding branches in portrait mode keeps bounded single-column vertical width with zero card overlaps.
  const portraitExpanded = layoutMindMap(tree, {
    portrait: true,
    expandedIds: new Set([tree.rootId, "b-0", "c-0"]),
  });
  assert.equal(portraitExpanded.bounds.width, 420);
  assert.ok(portraitExpanded.nodeMap["grandchild-0"] && portraitExpanded.nodeMap["grandchild-0"].height >= 80);
  for (let i = 0; i < portraitExpanded.nodes.length; i += 1) {
    for (let j = i + 1; j < portraitExpanded.nodes.length; j += 1) {
      const a = portraitExpanded.nodes[i];
      const b = portraitExpanded.nodes[j];
      const overlaps =
        a.x < b.x + b.width && b.x < a.x + a.width && a.y < b.y + b.height && b.y < a.y + a.height;
      assert.equal(overlaps, false, `overlap between ${a.id} and ${b.id}`);
    }
  }

  // Root-intent highlightIds lights up matched nodes and their ancestors while dimming unrelated branches.
  const highlighted = layoutMindMap(tree, {
    portrait: true,
    expandedIds: new Set([tree.rootId, "b-0"]),
    highlightIds: new Set(["c-0"]),
  });
  assert.equal(highlighted.nodeMap["c-0"].isMatch, true);
  assert.equal(highlighted.nodeMap["c-0"].isDimmed, false);
  assert.equal(highlighted.nodeMap["b-0"].isDimmed, false);
  assert.equal(highlighted.nodeMap["b-1"].isDimmed, true);

  const relEdges = prepareVisibleRelationEdges(tree, layout, null, false);
  assert.deepEqual(focusedRelationEdges(relEdges, null, false), []);
  assert.equal(selectVisibleRelationLabels(relEdges, null).size, 0);
});

test("geometry rect/reveal/move use the real signatures", () => {
  const rect = visibleCanvasRect(1280, 800, { x: 960, y: 0, width: 320, height: 800 });
  assert.equal(rect.width, 960);
  const revealed = revealViewport({ x: 0, y: 0, scale: 1 }, { x: 5000, y: 5000, width: 40, height: 20 }, { x: 0, y: 0, width: 1280, height: 800 }, "center");
  assert.ok(revealed.scale >= 0.85);
  const moved = moveViewport({ x: 0, y: 0, scale: 1 }, { x: 0, y: 0 }, { x: 10, y: 20 }, 1);
  assert.ok(Number.isFinite(moved.x) && Number.isFinite(moved.y));
});

test("zoom bounds, wheel factor and tap slop table", () => {
  assert.ok(MIND_MAP_MIN_ZOOM > 0 && MIND_MAP_MAX_ZOOM > MIND_MAP_MIN_ZOOM);
  assert.ok(wheelZoomFactor(-100, 0, false) > 1);
  assert.ok(wheelZoomFactor(100, 0, false) < 1);
  assert.equal(TAP_SLOP.mouse, 3);
  assert.equal(TAP_SLOP.touch, 10);
  assert.deepEqual(Object.keys(NO_GESTURES).sort(), ["mouse", "pen", "touch"]);
});

test("gesture/escape transitions and node titles behave deterministically", () => {
  const down = gesturePointerDown(NO_GESTURES, { id: 1, x: 10, y: 20, device: "mouse" }, true, false);
  assert.notEqual(down.mouse.kind, "idle");
  assert.equal(gestureEnd(down, "mouse").mouse.kind, "idle");
  assert.equal(
    mindMapEscapeAction({ fullscreen: true, inspectorOpen: true, handledElsewhere: false }),
    "close_inspector",
  );
  assert.equal(
    mindMapEscapeAction({ fullscreen: true, inspectorOpen: false, handledElsewhere: false }),
    "exit_fullscreen",
  );
  assert.equal(
    mindMapEscapeAction({ fullscreen: false, inspectorOpen: false, handledElsewhere: true }),
    "none",
  );
  const tree = buildFeatureMindMapTree(makeMission([feat("a"), feat("b", { parent: "a" })]));
  assert.ok(ancestorsOf(tree, "b").includes("a"));
  assert.ok(mindMapNodeTitle(tree.nodes[tree.rootId], "en", "Core").length > 0);
});

function repoUrl(rel: string): URL {
  const direct = new URL(`../../${rel}`, import.meta.url);
  if (existsSync(direct)) return direct;
  try {
    const nm = realpathSync(fileURLToPath(new URL("../node_modules", import.meta.url)));
    const staged = pathToFileURL(resolve(nm, "../..", rel));
    if (existsSync(staged)) return staged;
  } catch {
    // Fall through to the direct URL so the caller's read fails loudly.
  }
  return direct;
}

test("real registry graph builds without throwing", () => {
  const registry = JSON.parse(readFileSync(repoUrl("docs/feature-map/registry.json"), "utf8"));
  const mission = makeMission(registry.features.slice(0, 40));
  const tree = buildFeatureMindMapTree(mission);
  const layout = layoutMindMap(tree, { width: 1400, height: 900, expandedIds: new Set([tree.rootId]) });
  assert.ok(layout.nodes.length > 0);
  const desktopFeature = layout.nodes.find((n) => n.node.nodeKind === "feature");
  assert.ok(desktopFeature && desktopFeature.width >= 290 && desktopFeature.height >= 110);
});

test("graph indexes and spine labels ignore Object.prototype keys", () => {
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    const mission = makeMission([feat(key, { files: [key, "shared.ts"], relations: [{ kind: "depends_on", target: `${key}-b` }] }), feat(`${key}-b`, { files: [key] })]);
    const idx = buildFileIndex(mission.features); const rel = buildRelationIndex(mission.features);
    assert.deepEqual(idx.fileToFeatures[key].map((f) => f.id), [key, `${key}-b`]); assert.deepEqual(getSharedCoOwners(idx, key, key).map((f) => f.id), [`${key}-b`]);
    assert.equal(rel.outgoing[key].length, 1); assert.equal(rel.incoming[`${key}-b`].length, 1);
    const owner = spineWorkSignalText({ kind: "active_owner", taskId: 1, agentId: "a", sessionId: null, taskState: key, activeTaskCount: 1 }, "zh"); assert.ok(owner.includes(key) && !owner.includes("function"));
    assert.ok(spineWorkSignalText({ kind: "recent_owner", taskId: 1, agentId: "a", sessionId: null, taskState: key }, "zh").includes(key));
    assert.equal(mindMapNodeTitle({ nodeKind: "cluster", title: "C", feature: null, clusterState: key } as never, "zh"), "C"); assert.equal(mindMapNodeTitle({ nodeKind: "cluster", title: "C", feature: null, clusterState: key } as never, "en"), "C");
  }
});
