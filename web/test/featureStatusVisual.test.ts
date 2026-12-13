import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

const memStorage = new Map<string, string>();
if (!globalThis.localStorage) {
  Object.defineProperty(globalThis, "localStorage", {
    value: {
      getItem: (k: string) => memStorage.get(k) ?? null,
      setItem: (k: string, v: string) => memStorage.set(k, String(v)),
      removeItem: (k: string) => memStorage.delete(k),
      clear: () => memStorage.clear(),
    },
    configurable: true,
    writable: true,
  });
}

const ReactNs = await import("react");
const React = (ReactNs as { default?: typeof ReactNs }).default ?? ReactNs;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");

import { normalizeFeatureMap, type FeatureMission } from "../src/features.ts";
import { buildActiveSpineModel, buildFeatureMindMapTree, buildRelationIndex } from "../src/featuresGraph.ts";
import { buildArchitectureModel } from "../src/architectureModel.ts";
import {
  buildDomainLandscape,
  deriveMissionStatusSummary,
  directDependencyRoles,
  evidenceGapLabel,
  evidenceGapNextStep,
  humanizeTruthReason,
  truthSegmentWidths,
} from "../src/featureStatusVisual.ts";

const { ActiveSpineView } = await import("../src/components/features/ActiveSpineView.tsx");
const { ArchitectureView } = await import("../src/components/features/ArchitectureView.tsx");
const { FeatureMindMap } = await import("../src/components/features/FeatureMindMap.tsx");

function makeMission(
  features: Array<Record<string, unknown>>,
  missionOverrides: Record<string, unknown> = {},
): FeatureMission {
  return normalizeFeatureMap({
    generated_at_ms: 10_000,
    missions: [
      {
        id: 1,
        text: "Spawn RSI",
        text_zh: "Spawn 自迭代核心任务",
        baseline: "01adf11bc070",
        mapping: { kind: "file", path: "docs/feature-map/registry.json", error: null },
        features,
        ...missionOverrides,
      },
    ],
  }).missions[0];
}

test("deriveMissionStatusSummary classifies all seven closed verdicts accurately", () => {
  const empty = makeMission([]);
  assert.equal(deriveMissionStatusSummary(empty).verdict, "empty");

  const media = makeMission(
    [
      { id: "m1", title: "Clip 1", single_truth: { kind: "undefined" } },
      { id: "m2", title: "Clip 2", single_truth: { kind: "undefined" } },
    ],
    { id: 2, truth_supported: false },
  );
  const mediaSummary = deriveMissionStatusSummary(media);
  assert.equal(mediaSummary.verdict, "undefined_only");
  assert.equal(mediaSummary.badgeZh, "纯目标规约");

  const pending = makeMission(
    [
      { id: "a", title: "Cap A", single_truth: { kind: "verified", commit: "01adf11b", proof_hash: "sha256:aaa" } },
      { id: "b", title: "Cap B", single_truth: { kind: "unproven", reason: "no cryptographically verified task for feature" } },
      { id: "c", title: "Cap C", single_truth: { kind: "unproven", reason: "no cryptographically verified task for feature" } },
    ],
    { gate_rejections: 2 },
  );
  const pendingSummary = deriveMissionStatusSummary(pending);
  assert.equal(pendingSummary.verdict, "baseline_pending");
  assert.equal(pendingSummary.livePct, 0);
  assert.equal(pendingSummary.verifiedPlusLivePct, 33);
  assert.ok(pendingSummary.headlineZh.includes("门禁驳回 2 次"));
  assert.ok(pendingSummary.headlineZh.includes("尚无通过加密链路验证的任务或基线签核"));

  const partial = makeMission([
    { id: "a", title: "Cap A", single_truth: { kind: "live", commit: "01adf11b", proof_hash: "sha256:aaa", deploy_event: 10 } },
    { id: "b", title: "Cap B", single_truth: { kind: "unproven", reason: "waiting" } },
  ]);
  const partialSummary = deriveMissionStatusSummary(partial);
  assert.equal(partialSummary.verdict, "partial_live");
  assert.equal(partialSummary.livePct, 50);

  const allLive = makeMission([
    { id: "a", title: "Cap A", single_truth: { kind: "live", commit: "01adf11b", proof_hash: "sha256:aaa", deploy_event: 10 } },
  ]);
  assert.equal(deriveMissionStatusSummary(allLive).verdict, "all_live");

  const blocked = makeMission(
    [{ id: "a", title: "Cap A", single_truth: { kind: "unproven", reason: "waiting" } }],
    { blocker: { kind: "main_red", scenario: "check-web", main: "01adf11b", failure_count: 1, failures: ["foo"] } },
  );
  assert.equal(deriveMissionStatusSummary(blocked).verdict, "blocked");

  const drift = makeMission([
    { id: "a", title: "Cap A", single_truth: { kind: "unverified_live_drift", deploy_event: 9, reason: "no proof" } },
  ]);
  assert.equal(deriveMissionStatusSummary(drift).verdict, "drift");
});

test("humanizeTruthReason translates common server reasons in zh and preserves unknown/en text", () => {
  assert.equal(
    humanizeTruthReason("no cryptographically verified task for feature", "zh"),
    "尚无通过加密链路验证的任务或基线签核",
  );
  assert.equal(
    humanizeTruthReason("live deployment lacks cryptographic verification proof", "zh"),
    "线上部署缺少加密验证证明（未验漂移）",
  );
  assert.equal(
    humanizeTruthReason("unverified dependencies: cap-a, cap-b", "zh"),
    "存在未验证的上游依赖：cap-a, cap-b",
  );
  assert.equal(
    humanizeTruthReason("unproven children: slice-x", "zh"),
    "存在待证明的子能力：slice-x",
  );
  assert.equal(
    humanizeTruthReason("no cryptographically verified task for feature", "en"),
    "no cryptographically verified task for feature",
  );
  assert.equal(humanizeTruthReason("custom edge detail", "zh"), "custom edge detail");
});

test("buildDomainLandscape and directDependencyRoles group leaf capabilities and map neighbors", () => {
  const mission = makeMission([
    { id: "dom-a", title: "Domain A", title_zh: "核心运行时", kind: "domain", single_truth: { kind: "unproven", reason: "x" } },
    {
      id: "cap-1",
      title: "Bridge",
      parent: "dom-a",
      single_truth: { kind: "live", commit: "abc12345", proof_hash: "sha256:111", deploy_event: 5 },
    },
    {
      id: "cap-2",
      title: "Scheduler",
      parent: "dom-a",
      relations: [{ kind: "depends_on", target: "cap-1" }],
      single_truth: { kind: "verified", commit: "abc12345", proof_hash: "sha256:222" },
    },
    { id: "dom-b", title: "Domain B", title_zh: "观测告警", kind: "domain", single_truth: { kind: "unproven", reason: "x" } },
    {
      id: "cap-3",
      title: "Alerts",
      parent: "dom-b",
      relations: [{ kind: "depends_on", target: "cap-2" }],
      single_truth: { kind: "unverified_live_drift", deploy_event: 5, reason: "no proof" },
    },
  ]);

  const groups = buildDomainLandscape(mission);
  assert.equal(groups.length, 2);
  // Drift domain sorts ahead of healthy domain even when smaller.
  assert.equal(groups[0].id, "dom-b");
  assert.equal(groups[0].features.map((f) => f.id).join(","), "cap-3");
  assert.equal(groups[1].id, "dom-a");
  assert.equal(groups[1].total, 2);

  const rel = buildRelationIndex(mission.features);
  const roles = directDependencyRoles("cap-2", rel);
  assert.deepEqual([...roles.upstreamIds], ["cap-1"]);
  assert.deepEqual([...roles.downstreamIds], ["cap-3"]);

  const segments = truthSegmentWidths({
    live: 2,
    verified: 1,
    unproven: 1,
    unverified_live_drift: 0,
    undefined: 0,
  });
  assert.deepEqual(segments, [
    { kind: "live", count: 2, pct: 50 },
    { kind: "verified", count: 1, pct: 25 },
    { kind: "unproven", count: 1, pct: 25 },
  ]);
});

test("buildActiveSpineModel respects single_truth.kind live when legacy state field is omitted", () => {
  const liveNoLegacyState = makeMission([
    {
      id: "cap-a",
      title: "Cap A",
      single_truth: { kind: "live", commit: "01adf11b", proof_hash: "sha256:aaa", deploy_event: 12 },
    },
    {
      id: "cap-b",
      title: "Cap B",
      relations: [{ kind: "depends_on", target: "cap-a" }],
      single_truth: { kind: "verified", commit: "01adf11b", proof_hash: "sha256:bbb" },
    },
  ]);
  const model = buildActiveSpineModel(liveNoLegacyState, buildRelationIndex(liveNoLegacyState.features), null);
  assert.equal(model.kind, "active_work");
  assert.equal(model.summary.liveCount, 1);
  assert.deepEqual(
    model.spine.map((n) => n.feature.id),
    ["cap-b"],
  );
  assert.deepEqual(
    model.upstream.map((u) => u.feature.id),
    ["cap-a"],
  );
});

test("SSR render exposes landscape tiles, truth filtering, architecture flow strip, and mindmap legend", () => {
  i18n.setLocale("zh");
  const mission = makeMission([
    { id: "domain-dashboard-web", title: "Web", title_zh: "Web 控制台", kind: "domain", single_truth: { kind: "unproven", reason: "waiting" } },
    {
      id: "cap-web-shell-design-system",
      title: "Web Shell",
      title_zh: "Web 外壳",
      parent: "domain-dashboard-web",
      single_truth: { kind: "live", commit: "01adf11b", proof_hash: "sha256:1", deploy_event: 5 },
    },
    {
      id: "cap-feature-map-status",
      title: "Feature Map",
      title_zh: "能力地图",
      parent: "domain-dashboard-web",
      relations: [{ kind: "depends_on", target: "cap-web-shell-design-system" }],
      single_truth: { kind: "verified", commit: "01adf11b", proof_hash: "sha256:2" },
    },
    {
      id: "cap-bridge-events",
      title: "Bridge & Events",
      title_zh: "桥接与事件核心",
      single_truth: { kind: "live", commit: "01adf11b", proof_hash: "sha256:3", deploy_event: 5 },
    },
    { id: "domain-storage-postgres", title: "Postgres", title_zh: "数据库账本", kind: "domain", single_truth: { kind: "unproven", reason: "waiting" } },
    {
      id: "cap-postgres-event-log",
      title: "Event Log",
      title_zh: "事件账本",
      parent: "domain-storage-postgres",
      single_truth: { kind: "unproven", reason: "no cryptographically verified task for feature" },
    },
    {
      id: "cap-unproven-ui",
      title: "Draft Panel",
      title_zh: "草稿面板",
      parent: "domain-dashboard-web",
      single_truth: { kind: "unproven", reason: "no cryptographically verified task for feature" },
    },
  ]);
  const rel = buildRelationIndex(mission.features);
  const noop = () => {};

  const spineHtml = renderToStaticMarkup(
    React.createElement(ActiveSpineView, {
      mission,
      model: buildActiveSpineModel(mission, rel, null),
      selectedNodeId: null,
      relationIndex: rel,
      truthFilter: "unproven",
      onSelectTruthFilter: noop,
      onSelectFeature: noop,
      onResetFocus: noop,
      onOpenSession: noop,
    }),
  );
  assert.ok(spineHtml.includes('data-capability-landscape="true"'));
  assert.ok(spineHtml.includes('data-landscape-domain="domain-dashboard-web"'));
  assert.ok(spineHtml.includes('data-landscape-cap="cap-unproven-ui"'));
  assert.ok(spineHtml.includes("当前推进 · 待证明"));
  assert.ok(spineHtml.includes("尚无通过加密链路验证的任务或基线签核"));

  const archHtml = renderToStaticMarkup(
    React.createElement(ArchitectureView, {
      model: buildArchitectureModel(mission, rel),
      selectedNodeId: null,
      onSelectFeature: noop,
      onJumpToMindMap: noop,
    }),
  );
  assert.ok(archHtml.includes('data-architecture-flow-strip="true"'));

  const mindMapHtml = renderToStaticMarkup(
    React.createElement(FeatureMindMap, {
      mission,
      tree: buildFeatureMindMapTree(mission),
      relationIndex: rel,
      groupingMode: "auto",
      onGroupingModeChange: noop,
      selectedNodeId: null,
      onSelectNode: noop,
      focusTrigger: 0,
      fullscreen: false,
      onToggleFullscreen: noop,
    }),
  );
  assert.ok(mindMapHtml.includes('data-mindmap-truth-legend="true"'));
  assert.ok(mindMapHtml.includes("已验证"));
});

test("evidence gap causes name the missing kind and the next step in both locales", () => {
  assert.equal(evidenceGapLabel("missing_signature", "zh"), "缺少签核");
  assert.equal(evidenceGapLabel("missing_signature", "en"), "No signature");
  assert.equal(evidenceGapLabel("stale_signature", "zh"), "签核过期");
  assert.equal(evidenceGapLabel("untrusted_signature", "zh"), "签核不受信");
  assert.equal(evidenceGapLabel("verification_failed", "zh"), "校验失败");
  assert.equal(evidenceGapLabel("dependency_unverified", "zh"), "依赖未验证");
  assert.match(evidenceGapNextStep("missing_signature", "zh"), /受信验证端/);
  assert.match(
    evidenceGapNextStep("missing_signature", "en", "Server step text"),
    /Server step text/,
  );
  assert.match(evidenceGapNextStep("stale_signature", "en"), /deployed commit/);
});
