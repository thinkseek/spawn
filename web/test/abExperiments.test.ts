import assert from "node:assert/strict";
import { test } from "node:test";
import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

import {
  buildFeatureLookup, categoryLabel, etaConversionOf, filterAbExperiments,
  formatMetricPair, formatSpeedup, normalizeAbExperiments, normalizeAbGains,
  normalizeFeatureRefs, normalizeScorecardAbScopes, resolveExperimentFeature,
  rollupAbByFeature, sourceLabel,
} from "../src/abExperiments.ts";
import { hashFor, routeFromHash } from "../src/navigation.ts";

const ReactNs = await import("react");
const React = (ReactNs as { default?: typeof ReactNs }).default ?? ReactNs;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { AbJourneyChart } = await import("../src/components/scorecard/AbJourneyChart.tsx");
const { AbAutomationWorkbench } = await import("../src/components/scorecard/AbAutomationWorkbench.tsx");
const { FeatureInspector } = await import("../src/components/features/FeatureInspector.tsx");
const { FeatureMindMap } = await import("../src/components/features/FeatureMindMap.tsx");
const { MissionsView } = await import("../src/components/missions/MissionsView.tsx");
const { normalizeFeatureMap } = await import("../src/features.ts");
const { buildFeatureMindMapTree, buildFileIndex, buildRelationIndex } = await import("../src/featuresGraph.ts");

const noop = () => {};
const render = <P extends object>(locale: "zh" | "en", C: React.ComponentType<P>, props: P) => {
  i18n.setLocale(locale);
  return renderToStaticMarkup(React.createElement(C, props));
};

test("normalizes ab_gains, ab_experiments, scorecard scopes, and computes eta + formatters", () => {
  const gains = normalizeAbGains({ samples: 2, improved: 2, neutral_plateau: 0, regressed: 0, chained_amdahl_e2e_speedup: 1.7778, latest_anchor_e2e_speedup: 1.3333, eta_conversion: 1.5 });
  assert.equal(gains.chained_amdahl_e2e_speedup, 1.7778);
  const scopes = normalizeScorecardAbScopes({
    scopes: [{
      scope: "mission", mission: 7,
      ab_experiments: [{
        seq: 10, at_ms: 1_700_000_000_000, mission_id: 7, task_id: 133, objective: 5, title: "perf(pa): tune stream",
        feature_id: null, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted",
        candidate: "3b6c030f7abe", stage_id: "pa_core_ab", base_value: 200, cand_value: 100,
        speedup: 2, e2e_weight: 0.5, amdahl_e2e_speedup: 1.3333, chained_e2e_speedup: 1.3333,
        bench_verdict: { verdict: "improved", speedup_bps: 20000 }, anchor_ref: "6834226",
      }],
    }],
  });
  assert.equal(scopes.length, 1);
  assert.equal(scopes[0].mission, 7);
  const exp = scopes[0].abExperiments[0];
  assert.equal(exp.bench_verdict, "improved");
  assert.equal(etaConversionOf(exp), 1.5);
  assert.equal(formatSpeedup(exp.speedup), "×2.00");
  assert.equal(formatSpeedup(null), "—");
  assert.equal(formatMetricPair(exp), "200ms → 100ms");
  assert.equal(categoryLabel("policy", "zh"), "策略");
  assert.equal(sourceLabel("metric_gate", "en"), "Metric");
});

test("resolves 3-tier implicit Feature Map linkage, filtering, and per-feature rollup", () => {
  const lookup = buildFeatureLookup(normalizeFeatureRefs({
    missions: [{
      id: 7,
      features: [
        { id: "cap-pa-android", title: "Android", kind: "capability", objectives: [5], evidence: { tasks: [{ id: 133 }], landings: [{ task: 155 }] } },
        { id: "domain-pa", title: "PA Domain", kind: "domain", objectives: [5], evidence: { tasks: [{ id: 133 }], landings: [] } },
      ],
    }],
  }));
  const exps = normalizeAbExperiments([
    { seq: 1, at_ms: 10, mission_id: 7, task_id: 131, objective: 1, feature_id: "cap-pa-core", category: "feature", source_kind: "direct_gate", gate_verdict: "accepted" },
    { seq: 2, at_ms: 20, mission_id: 7, task_id: 133, objective: 99, feature_id: null, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted", amdahl_e2e_speedup: 1.25, bench_verdict: { verdict: "improved" } },
    { seq: 3, at_ms: 30, mission_id: 7, task_id: 999, objective: 5, feature_id: null, category: "policy", source_kind: "paired_ab", gate_verdict: "rejected", amdahl_e2e_speedup: 0.9, bench_verdict: { verdict: "regressed" } },
    { seq: 4, at_ms: 40, mission_id: 7, task_id: 155, objective: 6, feature_id: null, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted", amdahl_e2e_speedup: 1.2, bench_verdict: { verdict: "improved" } },
  ]);
  assert.equal(resolveExperimentFeature(exps[0], lookup), "cap-pa-core");
  assert.equal(resolveExperimentFeature(exps[1], lookup), "cap-pa-android");
  assert.equal(resolveExperimentFeature(exps[2], lookup), "cap-pa-android");
  assert.equal(resolveExperimentFeature(exps[3], lookup), "cap-pa-android");
  assert.equal(filterAbExperiments(exps, { category: "all", source: "all", verdict: "all", featureId: "cap-pa-android", query: "" }, lookup).length, 3);
  assert.equal(filterAbExperiments(exps, { category: "policy", source: "paired_ab", verdict: "rejected", featureId: null, query: "#999" }, lookup).length, 1);

  const android = rollupAbByFeature(exps, lookup).get("cap-pa-android")!;
  assert.equal(android.total, 3);
  assert.equal(android.accepted, 2);
  assert.equal(android.rejected, 1);
  assert.equal(android.chainedE2e, 1.5);
  assert.equal(android.byCategory.policy, 1);
});

test("navigation round-trips #/scorecard?feature=<id>&mission=<m> deep links", () => {
  const raw = "#/scorecard?feature=cap-pa-ios-ui&mission=7";
  const parsed = routeFromHash(raw);
  assert.deepEqual(parsed, { view: "scorecard", detail: "cap-pa-ios-ui" });
  assert.equal(hashFor(parsed, raw), raw);
  assert.equal(hashFor(routeFromHash("#/scorecard?mission=7"), "#/scorecard?mission=7"), "#/scorecard?mission=7");
});

test("SSR renders AbJourneyChart, AbAutomationWorkbench, and FeatureInspector linked trail across empty & populated branches", () => {
  const lookup = buildFeatureLookup(normalizeFeatureRefs({
    missions: [{ id: 7, features: [{ id: "cap-pa-android-ui", title: "Android UI", objectives: [6], evidence: { tasks: [{ id: 155 }], landings: [] } }] }],
  }));
  const exps = normalizeAbExperiments([
    { seq: 1, at_ms: 1_700_000_000_000, mission_id: 7, task_id: 155, objective: 6, title: "perf(pa): tune stream", feature_id: "cap-pa-android-ui", category: "performance", source_kind: "paired_ab", gate_verdict: "accepted", candidate: "6ec771ea04f4", stage_id: "pa_core_ab", base_value: 200, cand_value: 100, speedup: 2, e2e_weight: 0.5, amdahl_e2e_speedup: 1.3333, chained_e2e_speedup: 1.3333, bench_verdict: { verdict: "improved" }, anchor_ref: "6834226" },
    { seq: 2, at_ms: 1_700_000_060_000, mission_id: 7, task_id: 156, objective: 6, title: "policy(pa): route guard", feature_id: null, category: "policy", source_kind: "metric_gate", gate_verdict: "rejected", candidate: "badc0ffee999", stage_id: "policy_ab", base_value: 10, cand_value: 12, speedup: 0.83, chained_e2e_speedup: 1.3333 },
  ]);
  const gains = normalizeAbGains({ samples: 1, improved: 1, chained_amdahl_e2e_speedup: 1.3333, latest_anchor_e2e_speedup: 1.3333, eta_conversion: 1.5 });

  assert.equal(render("zh", AbJourneyChart, { experiments: [], selectedSeq: null, onSelect: noop }), "");
  const svgHtml = render("zh", AbJourneyChart, { experiments: exps, selectedSeq: 1, onSelect: noop });
  for (const token of ["<svg", "来时的路", "×1.33", "η 150%", "<polygon"]) assert.ok(svgHtml.includes(token), `chart missing ${token}`);

  const emptyWb = render("en", AbAutomationWorkbench, { scopeTitle: "Mission #7", missionId: 7, missionChoices: [{ id: 7, label: "#7 PA" }], onSelectMission: noop, gains: normalizeAbGains({}), experiments: [], featureLookup: lookup });
  assert.ok(emptyWb.includes("No A/B experiments match"));

  const fullWb = render("zh", AbAutomationWorkbench, { scopeTitle: "任务 #7", missionId: 7, gains, experiments: exps, featureLookup: lookup, initialFeatureId: "cap-pa-android-ui" });
  for (const token of ["A/B 自动化实验台", "pa_core_ab", "基线 A", "候选 B", "cap-pa-android-ui", "#/features?mission=7", "#/missions?mission=7&amp;task=156"]) {
    assert.ok(fullWb.includes(token), `workbench missing ${token}`);
  }
  const directOnly = normalizeAbExperiments([
    { seq: 11, at_ms: 1_700_000_000_000, mission_id: 7, task_id: 160, title: "feat(web): direct gate run", category: "feature", source_kind: "direct_gate", gate_verdict: "accepted" },
    { seq: 12, at_ms: 1_700_000_060_000, mission_id: 7, task_id: 161, title: "policy(web): policy gate run", category: "policy", source_kind: "direct_gate", gate_verdict: "rejected" },
  ]);
  const directWb = render("zh", AbAutomationWorkbench, { scopeTitle: "全舰队", missionId: null, gains: normalizeAbGains({}), experiments: directOnly, featureLookup: lookup });
  assert.ok(directWb.includes("门禁通过 / 拒绝走势"), "feature-only scope should render honest gate outcome strip");
  assert.ok(directWb.includes("通过") && directWb.includes("拒绝"), "verdicts localized in zh mode");
  assert.ok(!directWb.includes("基线 → 候选"), "empty speedup columns hidden when zero paired benchmarks");

  const map = normalizeFeatureMap({
    generated_at_ms: 1_700_000_000_000,
    missions: [{
      id: 7, text: "PA",
      features: [{
        id: "cap-pa-android-ui", title: "Android UI", kind: "capability", objectives: [6],
        evidence: {
          tasks_total: 2,
          tasks: [
            { id: 155, state: "landed", candidate: "6ec771ea04f4aaaa", landed_commit: "9999888877776666", updated_at_ms: 1_700_000_000_000 },
            { id: 156, state: "reported", candidate: "badc0ffee999", gate_gap: { event: 404, missing: "missing Test(cargo test -p spawn-cli)", at_ms: 1_700_000_060_000 }, updated_at_ms: 1_700_000_060_000 },
          ],
        },
      }],
    }],
  });
  const mission = map.missions[0], tree = buildFeatureMindMapTree(mission);
  const abByFeature = rollupAbByFeature(exps, buildFeatureLookup([mission]));
  const rollup = abByFeature.get("cap-pa-android-ui")!;
  const inspHtml = render("zh", FeatureInspector, {
    mission, node: tree.nodes["cap-pa-android-ui"], tree,
    fileIndex: buildFileIndex(mission.features), relationIndex: buildRelationIndex(mission.features),
    abRollup: rollup, onSelectNode: noop, onOpenSession: noop, onClose: noop,
  });
  for (const token of [
    "隐式关联 A/B 实验（2）", "累积 E2E", "×1.33",
    "#/scorecard?feature=cap-pa-android-ui&amp;mission=7",
    "data-gate-evidence-gap=\"true\"", "missing Test(cargo test -p spawn-cli)",
    "data-squash-commit-mismatch=\"true\"", "99998888", "6ec771ea",
    "data-ab-trace-row=\"true\"", "#/missions?mission=7&amp;task=155", "anchor:6834226",
  ]) {
    assert.ok(inspHtml.includes(token), `inspector missing ${token}`);
  }
  const mindHtml = render("zh", FeatureMindMap, {
    mission, tree, relationIndex: buildRelationIndex(mission.features),
    groupingMode: "auto", onGroupingModeChange: noop, selectedNodeId: null, onSelectNode: noop,
    focusTrigger: 0, fullscreen: false, onToggleFullscreen: noop, abByFeature,
  });
  assert.ok(mindHtml.includes("2·×1.33"), "FeatureMindMap card should show implicit A/B count + chained gain badge");
  const missionsHtml = render("zh", MissionsView, {
    missions: {
      data: {
        generated_at_ms: 1_700_000_000_000, holds: [], residents: [],
        missions: [{
          id: 7, text: "PA", state: "active", paused: false, halted: false, hold: null,
          tasks: [], active_tasks: 0, open_objectives: 3, landed_count: 5,
        }],
      },
      error: null, checkedAt: 1_700_000_000_000, loading: false, refresh: noop,
    } as never,
    target: { missionId: 7, taskId: null },
  });
  for (const token of ["A/B 实验", "#/scorecard?mission=7"]) {
    assert.ok(missionsHtml.includes(token), `MissionsView missing ${token}`);
  }
});

test("isSafeHttpUrl allows only absolute http(s) URLs with a host", async () => {
  const { isSafeHttpUrl } = await import("../src/features.ts");
  for (const good of ["http://spawn.example/x", "https://spawn.example/x?y=1#z"]) assert.equal(isSafeHttpUrl(good), true, good);
  for (const bad of [null, undefined, "", "javascript:alert(1)", "JavaScript:alert(1)", "data:text/html,hi", "//evil.example", "/relative", "https://", "http://", "https://evil.example/a b", "ftp://x", " https://ok.example"])
    assert.equal(isSafeHttpUrl(bad), false, String(bad));
});
