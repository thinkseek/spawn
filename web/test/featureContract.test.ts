import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  missionFeatureModel,
  missionTruthSupported,
  normalizeFeatureMap,
} from "../src/features.ts";
import { loadMissionTruth } from "../src/featuresApi.ts";
import {
  buildHeadMismatch,
  buildUpdateDecision,
  CLIENT_BUILD_HEAD,
} from "../src/buildHead.ts";
import {
  parseFeatureCoverageResponse,
  parseFeatureTruthResponse,
} from "../src/featureCoverage.ts";

const FIXTURE_URL = new URL("./fixtures/feature-contract.json", import.meta.url);
const fixture = JSON.parse(readFileSync(FIXTURE_URL, "utf8"));

const HEAD_A = "0123456789abcdef0123456789abcdef01234567";
const HEAD_B = "fedcba9876543210fedcba9876543210fedcba98";

test("contract fixture is the Rust-generated spawn-feature-contract/v1 document", () => {
  assert.equal(fixture.schema, "spawn-feature-contract/v1");
  assert.ok(fixture.features_response, "features_response section present");
  assert.ok(fixture.truth_response, "truth_response section present");
  assert.ok(fixture.coverage_response, "coverage_response section present");
});

test("features_response parses with server_build_head and per-mission truth_supported", () => {
  const map = normalizeFeatureMap(fixture.features_response);
  assert.equal(map.server_build_head, HEAD_A);
  const byId = new Map(map.missions.map((mission) => [mission.id, mission]));

  const code = byId.get(1);
  const media = byId.get(2);
  assert.ok(code, "code mission #1 present");
  assert.ok(media, "non-code mission #2 (Media) present");

  assert.equal(code.truth_supported, true);
  assert.equal(code.mapping.kind, "file");
  assert.deepEqual(code.graph.single_truth_counts, {
    undefined: 2,
    unproven: 0,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  });
  assert.equal(code.graph.single_truth_root_proof_hash, null);
  assert.deepEqual(code.features[0].single_truth, { kind: "undefined" });
  assert.equal(media.truth_supported, false);
  assert.equal(media.mapping.kind, "objectives");
  assert.deepEqual(media.graph.single_truth_counts, {
    undefined: 1,
    unproven: 0,
    verified: 0,
    live: 0,
    unverified_live_drift: 0,
  });
  assert.deepEqual(media.features[0].single_truth, { kind: "undefined" });
  assert.equal("main_landings" in fixture.features_response, false);
  assert.equal("shipped_by_deploy" in code, false);
  assert.equal("shipped_by_deploy" in media, false);
  assert.equal("chain_verified_count" in code.graph, false);
  assert.equal("chain_pending_count" in code.graph, false);
  assert.equal("root_proof_hash" in code.graph, false);
  assert.equal("chain_verified" in code.features[0], false);
  assert.equal("chain_proof" in code.features[0], false);
});

test("MissionFeatureModel is a closed discriminated union on truth_supported", () => {
  const map = normalizeFeatureMap(fixture.features_response);
  const byId = new Map(map.missions.map((mission) => [mission.id, mission]));

  const codeModel = missionFeatureModel(byId.get(1) ?? null);
  assert.deepEqual(codeModel, {
    kind: "code-registry",
    missionId: 1,
    truthSupported: true,
    mappingKind: "file",
  });

  const mediaModel = missionFeatureModel(byId.get(2) ?? null);
  assert.deepEqual(mediaModel, {
    kind: "non-code",
    missionId: 2,
    truthSupported: false,
    mappingKind: "objectives",
  });

  assert.equal(missionTruthSupported(byId.get(1) ?? null), true);
  assert.equal(missionTruthSupported(byId.get(2) ?? null), false);
  assert.equal(missionFeatureModel(null), null);
  assert.equal(missionTruthSupported(null), true);
});

test("legacy payloads without truth_supported default to code-registry (backward compat)", () => {
  const legacy = normalizeFeatureMap({
    generated_at_ms: 1,
    missions: [
      {
        id: 7,
        text: "Old server mission",
        mapping: { kind: "objectives", path: null, error: null },
        objectives: [],
        features: [],
        counts: {},
        graph: {},
      },
    ],
  });
  const mission = legacy.missions[0];
  assert.equal(mission.truth_supported, true, "omitted flag defaults to supported");
  assert.equal(legacy.server_build_head, null, "omitted build head normalizes to null");
  assert.equal("shipped_by_deploy" in mission, false);
  assert.equal("chain_verified_count" in mission.graph, false);
  assert.equal(missionFeatureModel(mission)?.kind, "code-registry");
  assert.equal(missionTruthSupported(mission), true);
});

test("loadMissionTruth skips the truth fetch entirely for truth_supported=false", async () => {
  const controller = new AbortController();
  let calls = 0;
  const fakeRead = async () => {
    calls += 1;
    throw new Error("readFeatureTruth must not be called for a non-code mission");
  };

  const unsupported = await loadMissionTruth(
    controller.signal,
    { id: 2, truth_supported: false },
    fakeRead,
  );
  assert.equal(unsupported.kind, "unsupported");
  assert.equal(calls, 0, "no /api/features/truth request for Mission #2 Media");

  // A code mission still goes through the real reader with its mission id.
  let seenMission: number | null | undefined;
  const codeRead = async (_signal: AbortSignal, mission: number | null = null) => {
    seenMission = mission;
    return { kind: "loaded" as const, truth: { schema_version: 1 } as never };
  };
  const loaded = await loadMissionTruth(
    controller.signal,
    { id: 1, truth_supported: true },
    codeRead,
  );
  assert.equal(loaded.kind, "loaded");
  assert.equal(seenMission, 1);

  // A null mission (page-wide read) is allowed through.
  const pageRead = async (_signal: AbortSignal, mission: number | null = null) => {
    seenMission = mission;
    return { kind: "loaded" as const, truth: { schema_version: 1 } as never };
  };
  await loadMissionTruth(controller.signal, null, pageRead);
  assert.equal(seenMission, null);
});

test("buildHeadMismatch only fires for two non-empty differing heads", () => {
  assert.equal(buildHeadMismatch(HEAD_A, HEAD_B), true);
  assert.equal(buildHeadMismatch(HEAD_A, HEAD_A), false);
  assert.equal(buildHeadMismatch(null, HEAD_B), false, "null server head (older backend)");
  assert.equal(buildHeadMismatch("", HEAD_B), false);
  assert.equal(buildHeadMismatch(HEAD_A, ""), false, "empty client head (dev/tarball build)");
  // Under the Node test runner the Vite-injected constant is absent, so the
  // default client head is "" and a server head alone never flags stale.
  assert.equal(CLIENT_BUILD_HEAD, "");
  assert.equal(buildHeadMismatch(HEAD_A), false);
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
  const read = (rel: string) =>
    readFileSync(new URL(rel, import.meta.url), "utf8");

  const view = read("../src/components/features/FeatureMapView.tsx");
  assert.match(view, /truth_supported !== false/, "view gates on truth_supported");
  assert.match(view, /loadMissionTruth\(/, "view uses the gated loader");
  assert.match(view, /kind: "unsupported"/, "view keys an unsupported read");
  assert.match(view, /buildUpdateDecision\(/, "view compares build heads");
  assert.match(view, /requestServiceWorkerUpdate\(/, "view refreshes the SW on mismatch");
  assert.match(view, /data-testid="build-update-notice"/, "update notice rendered");
  assert.match(view, /data-truth="unsupported"/, "TruthNote marks non-code state");
  assert.match(view, /single_truth_counts/, "view renders canonical single_truth_counts");
  assert.match(view, /single_truth_root_proof_hash/, "view renders single_truth_root_proof_hash");
  assert.match(view, /data-drift-warning="true"/, "view surfaces unverified_live_drift warning");
  assert.match(view, /release_evidence/, "view renders separated release evidence");
  assert.match(view, /data-runtime-state/, "view names the runtime observation");
  assert.match(view, /evidenceGapNextStep/, "view renders the missing-evidence next step");

  const inspector = read("../src/components/features/FeatureInspector.tsx");
  assert.match(inspector, /data-single-truth-panel=\{truth\.kind\}/, "inspector renders SingleTruthPanel");
  assert.match(inspector, /unverified_live_drift/, "inspector handles unverified_live_drift");
  assert.match(inspector, /ReleaseEvidenceGrid/, "inspector separates deploy, baseline, verification and runtime");
  assert.match(inspector, /data-evidence-next-step="true"/, "inspector renders the next step");

  const spine = read("../src/components/features/ActiveSpineView.tsx");
  assert.match(spine, /data-single-truth=\{truth\.kind\}/, "spine uses canonical single_truth badge");

  const arch = read("../src/components/features/ArchitectureView.tsx");
  assert.match(arch, /entity\.truthCounts/, "architecture uses canonical truthCounts");

  const mind = read("../src/components/features/FeatureMindMap.tsx");
  assert.match(mind, /data-single-truth=\{feature\.single_truth\.kind\}/, "mindmap uses canonical single_truth");

  const featuresSrc = read("../src/features.ts");
  const legacyToken =
    /\b(chain_verified|chain_verified_count|chain_pending_count|shipped_by_deploy|LegacyTruthFallbackCtx|main_landings|FeatureChainProof|FeatureChainLeafProof|normalizeChainProof)\b/;
  for (const [label, src] of [
    ["features.ts", featuresSrc],
    ["FeatureMapView.tsx", view],
    ["FeatureInspector.tsx", inspector],
    ["ActiveSpineView.tsx", spine],
    ["ArchitectureView.tsx", arch],
    ["FeatureMindMap.tsx", mind],
  ]) {
    assert.doesNotMatch(src, legacyToken, `${label} must not reference removed legacy truth fields`);
  }

  const api = read("../src/featuresApi.ts");
  assert.match(api, /mission\.truth_supported === false/, "API gate checks the flag");
  assert.match(api, /kind: "unsupported"/, "API returns unsupported without fetch");

  const config = read("../vite.config.ts");
  assert.match(config, /__SPAWN_BUILD_HEAD__/, "vite injects the build head constant");
  assert.match(config, /SPAWN_BUILD_HEAD/, "vite reads SPAWN_BUILD_HEAD env");
  assert.match(config, /git", \["rev-parse", "HEAD"\]/, "vite falls back to git HEAD");

  const entry = read("../src/main.tsx");
  assert.match(entry, /CLIENT_BUILD_HEAD/, "entry references the baked head");
  assert.match(entry, /registration\.update\(\)/, "entry refreshes the SW on load");

  const sw = read("../src/pwa/sw.js");
  assert.match(sw, /spawn-shell-v4/, "SW cache version bumped for the contract release");
});
