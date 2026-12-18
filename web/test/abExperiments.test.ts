import assert from "node:assert/strict";
import { test } from "node:test";
import {
  buildFeatureLookup, etaConversionOf, filterAbExperiments,
  normalizeAbExperiments, normalizeAbGains, normalizeFeatureRefs,
  resolveExperimentFeature, rollupAbByFeature,
} from "../src/abExperiments.ts";

test("normalizes ab_gains + ab_experiments and computes eta conversion", () => {
  const gains = normalizeAbGains({ samples: 2, improved: 2, chained_amdahl_e2e_speedup: 1.7778, latest_anchor_e2e_speedup: 1.3333, eta_conversion: 1.5 });
  assert.equal(gains.chained_amdahl_e2e_speedup, 1.7778);
  const exps = normalizeAbExperiments([{
    seq: 10, at_ms: 1000, mission_id: 7, task_id: 133, objective: 5, title: "perf(pa): tune stream",
    feature_id: null, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted",
    candidate: "3b6c030f7abe", stage_id: "pa_core_ab", base_value: 200, cand_value: 100,
    speedup: 2, e2e_weight: 0.5, amdahl_e2e_speedup: 1.3333, chained_e2e_speedup: 1.3333,
    bench_verdict: { verdict: "improved", speedup_bps: 20000 }, anchor_ref: "9e5f5cb",
  }]);
  assert.equal(exps.length, 1);
  assert.equal(exps[0].bench_verdict, "improved");
  assert.equal(etaConversionOf(exps[0]), 1.5);
});

test("resolves Feature Map linkage across contracted, task, and objective tiers", () => {
  const lookup = buildFeatureLookup(normalizeFeatureRefs({
    missions: [{
      id: 7,
      features: [{ id: "cap-pa-android", title: "Android", objectives: [5], evidence: { tasks: [{ id: 133 }], landings: [] } }],
    }],
  }));
  const exps = normalizeAbExperiments([
    { seq: 1, at_ms: 1, mission_id: 7, task_id: 131, objective: 1, feature_id: "cap-pa-core", category: "feature", source_kind: "direct_gate", gate_verdict: "accepted" },
    { seq: 2, at_ms: 2, mission_id: 7, task_id: 133, objective: 99, feature_id: null, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted" },
    { seq: 3, at_ms: 3, mission_id: 7, task_id: 999, objective: 5, feature_id: null, category: "policy", source_kind: "direct_gate", gate_verdict: "rejected" },
  ]);
  assert.equal(resolveExperimentFeature(exps[0], lookup), "cap-pa-core");
  assert.equal(resolveExperimentFeature(exps[1], lookup), "cap-pa-android");
  assert.equal(resolveExperimentFeature(exps[2], lookup), "cap-pa-android");
  const onlyAndroid = filterAbExperiments(exps, { category: "all", source: "all", verdict: "all", featureId: "cap-pa-android", query: "" }, lookup);
  assert.equal(onlyAndroid.length, 2);
  const rolled = rollupAbByFeature(
    normalizeAbExperiments([
      { seq: 1, at_ms: 10, mission_id: 7, task_id: 133, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted", amdahl_e2e_speedup: 1.25, bench_verdict: { verdict: "improved" } },
      { seq: 2, at_ms: 20, mission_id: 7, objective: 5, category: "policy", source_kind: "paired_ab", gate_verdict: "rejected", amdahl_e2e_speedup: 0.9, bench_verdict: { verdict: "regressed" } },
      { seq: 3, at_ms: 30, mission_id: 7, task_id: 133, category: "performance", source_kind: "paired_ab", gate_verdict: "accepted", amdahl_e2e_speedup: 1.2, bench_verdict: { verdict: "improved" } },
    ]),
    lookup,
  );
  const android = rolled.get("cap-pa-android")!;
  assert.equal(android.total, 3);
  assert.equal(android.accepted, 2);
  assert.equal(android.rejected, 1);
  assert.equal(android.chainedE2e, 1.5);
  assert.equal(android.byCategory.policy, 1);
});
