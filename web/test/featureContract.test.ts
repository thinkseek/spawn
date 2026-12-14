import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { missionFeatureModel, missionTruthSupported, normalizeFeatureMap } from "../src/features.ts";
import { loadMissionTruth } from "../src/featuresApi.ts";
import { buildHeadMismatch, buildUpdateDecision, CLIENT_BUILD_HEAD } from "../src/buildHead.ts";
import { parseFeatureCoverageResponse, parseFeatureTruthResponse } from "../src/featureCoverage.ts";

const readRel = (rel: string) => readFileSync(new URL(rel, import.meta.url), "utf8");
const fixture = JSON.parse(readRel("./fixtures/feature-contract.json"));
const HEAD_A = "0123456789abcdef0123456789abcdef01234567";
const HEAD_B = "fedcba9876543210fedcba9876543210fedcba98";
const zeroCounts = (undefinedCount: number) => ({
  undefined: undefinedCount, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0,
});

test("contract fixture is the Rust-generated spawn-feature-contract/v1 document", () => {
  assert.equal(fixture.schema, "spawn-feature-contract/v1");
  for (const k of ["features_response", "truth_response", "coverage_response"] as const) {
    assert.ok(fixture[k], `${k} present`);
  }
});

test("features_response parses with server_build_head and per-mission truth_supported", () => {
  const map = normalizeFeatureMap(fixture.features_response);
  assert.equal(map.server_build_head, HEAD_A);
  const byId = new Map(map.missions.map((m) => [m.id, m]));
  const code = byId.get(1);
  const media = byId.get(2);
  assert.ok(code && media);

  assert.equal(code.truth_supported, true);
  assert.equal(code.mapping.kind, "file");
  assert.deepEqual(code.graph.single_truth_counts, zeroCounts(2));
  assert.equal(code.graph.single_truth_root_proof_hash, null);
  assert.deepEqual(code.features[0].single_truth, { kind: "undefined" });

  assert.equal(media.truth_supported, false);
  assert.equal(media.mapping.kind, "objectives");
  assert.deepEqual(media.graph.single_truth_counts, zeroCounts(1));
  assert.deepEqual(media.features[0].single_truth, { kind: "undefined" });

  assert.equal("main_landings" in fixture.features_response, false);
  for (const [obj, keys] of [
    [code, ["shipped_by_deploy"]],
    [media, ["shipped_by_deploy"]],
    [code.graph, ["chain_verified_count", "chain_pending_count", "root_proof_hash"]],
    [code.features[0], ["chain_verified", "chain_proof"]],
  ] as const) {
    for (const k of keys) assert.equal(k in obj, false, k);
  }
});

test("MissionFeatureModel is a closed discriminated union on truth_supported", () => {
  const byId = new Map(normalizeFeatureMap(fixture.features_response).missions.map((m) => [m.id, m]));
  assert.deepEqual(missionFeatureModel(byId.get(1) ?? null), {
    kind: "code-registry", missionId: 1, truthSupported: true, mappingKind: "file",
  });
  assert.deepEqual(missionFeatureModel(byId.get(2) ?? null), {
    kind: "non-code", missionId: 2, truthSupported: false, mappingKind: "objectives",
  });
  assert.equal(missionTruthSupported(byId.get(1) ?? null), true);
  assert.equal(missionTruthSupported(byId.get(2) ?? null), false);
  assert.equal(missionFeatureModel(null), null);
  assert.equal(missionTruthSupported(null), true);
});

test("legacy payloads without truth_supported default to code-registry (backward compat)", () => {
  const legacy = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [{
      id: 7, text: "Old server mission",
      mapping: { kind: "objectives", path: null, error: null },
      objectives: [], features: [], counts: {}, graph: {},
    }],
  });
  const mission = legacy.missions[0];
  assert.equal(mission.truth_supported, true);
  assert.equal(legacy.server_build_head, null);
  assert.equal("shipped_by_deploy" in mission, false);
  assert.equal("chain_verified_count" in mission.graph, false);
  assert.equal(missionFeatureModel(mission)?.kind, "code-registry");
  assert.equal(missionTruthSupported(mission), true);
});

test("loadMissionTruth skips the truth fetch entirely for truth_supported=false", async () => {
  const ctrl = new AbortController();
  let calls = 0;
  const unsupported = await loadMissionTruth(ctrl.signal, { id: 2, truth_supported: false }, async () => {
    calls += 1;
    throw new Error("readFeatureTruth must not be called for a non-code mission");
  });
  assert.equal(unsupported.kind, "unsupported");
  assert.equal(calls, 0);

  let seenMission: number | null | undefined;
  const okRead = async (_s: AbortSignal, mission: number | null = null) => {
    seenMission = mission;
    return { kind: "loaded" as const, truth: { schema_version: 1 } as never };
  };
  assert.equal((await loadMissionTruth(ctrl.signal, { id: 1, truth_supported: true }, okRead)).kind, "loaded");
  assert.equal(seenMission, 1);
  await loadMissionTruth(ctrl.signal, null, okRead);
  assert.equal(seenMission, null);
});

test("buildHeadMismatch only fires for two non-empty differing heads", () => {
  assert.equal(buildHeadMismatch(HEAD_A, HEAD_B), true);
  for (const [s, c] of [[HEAD_A, HEAD_A], [null, HEAD_B], ["", HEAD_B], [HEAD_A, ""], [HEAD_A, undefined]] as const) {
    assert.equal(buildHeadMismatch(s, c), false);
  }
  assert.equal(CLIENT_BUILD_HEAD, "");
});

test("buildUpdateDecision maps mismatch to an update-available decision", () => {
  const stale = buildUpdateDecision(HEAD_A, HEAD_B);
  assert.equal(stale.kind, "update-available");
  if (stale.kind === "update-available") {
    assert.equal(stale.serverHead, HEAD_A);
    assert.equal(stale.clientHead, HEAD_B);
  }
  assert.equal(buildUpdateDecision(HEAD_A, HEAD_A).kind, "up-to-date");
  assert.equal(buildUpdateDecision(null, HEAD_B).kind, "up-to-date");
});

test("fixture truth_response parses and reports the Scenario 1 closure (0 enforced)", () => {
  const truth = parseFeatureTruthResponse(fixture.truth_response);
  assert.equal(truth.schema_version, 1);
  assert.equal(truth.counts.enforced_violations, 0);
  assert.equal(truth.counts.static_cycle, 0);
  assert.equal(truth.counts.under_declared, 0);
  assert.equal(truth.purity.clean, true);
  assert.ok(Array.isArray(truth.findings));
});

test("fixture coverage_response parses through the strict coverage validator", () => {
  const coverage = parseFeatureCoverageResponse(fixture.coverage_response);
  assert.equal(coverage.root, "<spawn-root>");
  assert.ok(Array.isArray(coverage.features));
  assert.equal(coverage.report.counts.unassociated_wild, 0);
  assert.equal(coverage.report.counts.stale_references, 0);
});

test("view/api/config/source wiring implements the contract end to end", () => {
  const checks: Array<[string, RegExp[]]> = [
    ["../src/components/features/FeatureMapView.tsx", [
      /truth_supported !== false/, /loadMissionTruth\(/, /kind: "unsupported"/,
      /buildUpdateDecision\(/, /requestServiceWorkerUpdate\(/, /data-testid="build-update-notice"/,
      /data-truth="unsupported"/, /single_truth_counts/, /single_truth_root_proof_hash/,
      /data-drift-warning="true"/, /release_evidence/, /data-runtime-state/, /evidenceGapNextStep/,
    ]],
    ["../src/components/features/FeatureInspector.tsx", [
      /data-single-truth-panel=\{truth\.kind\}/, /unverified_live_drift/,
      /ReleaseEvidenceGrid/, /data-evidence-next-step="true"/,
    ]],
    ["../src/components/features/ActiveSpineView.tsx", [/data-single-truth=\{truth\.kind\}/]],
    ["../src/components/features/ArchitectureView.tsx", [/entity\.truthCounts/]],
    ["../src/components/features/FeatureMindMap.tsx", [/data-single-truth=\{feature\.single_truth\.kind\}/]],
    ["../src/featuresApi.ts", [/mission\.truth_supported === false/, /kind: "unsupported"/]],
    ["../vite.config.ts", [/__SPAWN_BUILD_HEAD__/, /SPAWN_BUILD_HEAD/, /git", \["rev-parse", "HEAD"\]/]],
    ["../src/main.tsx", [/CLIENT_BUILD_HEAD/, /registration\.update\(\)/]],
    ["../src/pwa/sw.js", [/spawn-shell-v4/]],
  ];
  for (const [path, res] of checks) {
    const src = readRel(path);
    for (const re of res) assert.match(src, re, `${path}: ${re}`);
  }
  const legacyToken =
    /\b(chain_verified|chain_verified_count|chain_pending_count|shipped_by_deploy|LegacyTruthFallbackCtx|main_landings|FeatureChainProof|FeatureChainLeafProof|normalizeChainProof)\b/;
  for (const path of [
    "../src/features.ts",
    "../src/components/features/FeatureMapView.tsx",
    "../src/components/features/FeatureInspector.tsx",
    "../src/components/features/ActiveSpineView.tsx",
    "../src/components/features/ArchitectureView.tsx",
    "../src/components/features/FeatureMindMap.tsx",
  ]) {
    assert.doesNotMatch(readRel(path), legacyToken, `${path} must not reference removed legacy truth fields`);
  }
});
