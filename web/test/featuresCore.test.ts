// Feature domain formatting, grouping, single-truth, and status visual contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as F from "../src/features.ts";
import * as SV from "../src/featureStatusVisual.ts";
import * as FA from "../src/featuresApi.ts";

test("closed feature vocabularies are non-empty and finite", () => {
  assert.deepEqual(F.STATES, ["planned", "implemented", "verified", "live"]);
  assert.ok(F.FEATURE_TRUTH_KINDS.length >= 5);
  assert.ok(F.EVIDENCE_GAPS.length >= 1);
  assert.deepEqual(F.ITERATIONS, ["iterating", "stable", "pending"]);
  assert.ok(F.FEATURE_KINDS.length >= 1);
  assert.ok(F.RELATION_KINDS.includes("depends_on"));
  for (const s of F.STATES) assert.ok(F.STATE_INFO[s]);
  for (const k of F.FEATURE_TRUTH_KINDS) assert.ok(F.TRUTH_INFO[k]);
});

test("locale labels are total for every state/truth/kind/relation", () => {
  for (const s of F.STATES) {
    assert.ok(F.stateLabel(s, "en").length > 0);
    assert.ok(F.stateLabel(s, "zh").length > 0);
    assert.ok(F.stateBlurb(s, "en").length > 0);
  }
  for (const k of F.FEATURE_TRUTH_KINDS) {
    assert.ok(F.featureTruthLabel(k, "en").length > 0);
    assert.ok(F.featureTruthLabel(k, "zh").length > 0);
  }
  for (const kind of F.FEATURE_KINDS) {
    assert.ok(F.featureKindLabel(kind, "en").length > 0);
    assert.ok(F.featureKindLabel(kind, "zh").length > 0);
  }
  for (const rel of F.RELATION_KINDS) {
    assert.ok(F.relationLabel(rel, "en").length > 0);
    assert.ok(F.relationLabel(rel, "zh", true).length > 0);
  }
});

test("grouping helpers partition features without loss", () => {
  const features = [
    { id: "a", state: "live", iteration: "stable", single_truth: { kind: "live" } },
    { id: "b", state: "planned", iteration: "iterating", single_truth: { kind: "undefined" } },
    { id: "c", state: "verified", iteration: "pending", single_truth: { kind: "verified" } },
  ] as never;
  const byTruth = F.groupByTruth(features);
  assert.ok(Array.isArray(byTruth));
  assert.ok(byTruth.reduce((n, g) => n + (g.features?.length ?? 0), 0) >= 3);
});

test("single-truth counts roll up the five variants", () => {
  const empty = F.emptySingleTruthCounts();
  assert.deepEqual(empty, { undefined: 0, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0 });
  const counts = F.countSingleTruth([{ single_truth: { kind: "live" } }] as never);
  assert.equal(counts.live, 1);
  const drift = F.countSingleTruth([{ single_truth: { kind: "unverified_live_drift" } }] as never);
  assert.equal(drift.unverified_live_drift, 1);
  assert.equal(drift.live, 0, "drift is not live");
});

test("pure text helpers and source classification", () => {
  assert.equal(F.featureTitle({ title: "Auth", title_zh: "认证" }, "zh"), "认证");
  assert.equal(F.featureTitle({ title: "Auth", title_zh: "认证" }, "en"), "Auth");
  assert.equal(F.featureSummary({ summary: "en", summary_zh: "zh" }, "zh"), "zh");
  assert.equal(F.missionText({ text: "Ship", text_zh: "发布" }, "zh"), "发布");
  assert.equal(F.isExternal({ native: false, url: "https://x" } as never), true);
  assert.equal(F.isExternal({ native: true, url: null } as never), false);
  assert.ok(F.sourceLabel({ ref: "docs/a.md", native: true, url: null } as never).includes("docs/a.md"));
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) assert.equal(F.sourceLabel({ kind: key, ref: `${key}:x`, native: true, url: null } as never), `${key} x`);
  assert.equal(F.objectiveName(3, 5), "3/005");
  assert.equal(F.objectiveName(3, null), "objective ?");
  assert.match(F.gapText({ kind: "unverified", objectives: [1, 2], detail: null } as never, 4, "en"), /4\/001/);
  assert.match(F.landingLabel({ commit: "abcdef123456", pr: 42 } as never, "1m ago", "en"), /abcdef1|#42/);
  assert.equal(F.newestVerification({ evidence: { verifications: [] } } as never), null);
});

test("missionFeatureModel is a closed union", () => {
  assert.equal(F.missionFeatureModel(null), null);
  assert.equal(F.missionTruthSupported(null), true);
  const code = { id: 1, truth_supported: true, mapping: { kind: "file" } } as never;
  assert.equal(F.missionFeatureModel(code)?.kind, "code-registry");
  const media = { id: 2, truth_supported: false, mapping: { kind: "objectives" } } as never;
  assert.equal(F.missionFeatureModel(media)?.kind, "non-code");
  assert.equal(F.missionTruthSupported(media), false);
});

test("status visual tables and summaries", () => {
  assert.ok(Object.keys(SV.TRUTH_BAR_TONE).length >= 5);
  for (const gap of F.EVIDENCE_GAPS) {
    assert.ok(SV.evidenceGapLabel(gap, "en").length > 0);
    assert.ok(SV.evidenceGapNextStep(gap, "en").length > 0);
  }
  assert.ok(SV.baselineTtlLabel({ signed: true, ttl_state: "fresh" }, "en").length > 0);
  assert.ok(SV.humanizeTruthReason("stale_baseline", "en").length > 0);
  const emptyMission = {
    id: 1,
    text: "Ship",
    text_zh: null,
    features: [],
    graph: { single_truth_counts: F.emptySingleTruthCounts() },
    baseline: "abc123",
    mapping: { head: "abc123" },
  } as never;
  assert.equal(SV.deriveMissionStatusSummary(emptyMission).total, 0);
  assert.deepEqual(SV.buildDomainLandscape(emptyMission), []);
  const dep = SV.directDependencyRoles(null, { outgoing: {}, incoming: {} } as never);
  assert.equal(dep.upstreamIds.size, 0);
  const widths = SV.truthSegmentWidths({ undefined: 2, unproven: 0, verified: 0, live: 0, unverified_live_drift: 0 });
  assert.ok(Array.isArray(widths));
});

test("feature api cache and backlog explanation", () => {
  const emptyMission = {
    id: 1,
    text: "Ship",
    text_zh: null,
    features: [],
    graph: { single_truth_counts: F.emptySingleTruthCounts() },
    mapping: { kind: "objectives" },
    backlog: "docs/backlog.md",
  } as never;
  assert.equal(FA.peekFeatureMap(), null);
  assert.equal(FA.peekFeatureTruth(999999), null);
  assert.deepEqual(FA.keyedTruthForMission(1, null), { missionId: 1, read: null });
  assert.equal(FA.visibleTruthRead(FA.EMPTY_KEYED_TRUTH, 1), null);
  assert.ok(Array.isArray(F.BACKLOG_MODES));
  assert.ok(F.backlogExplanation(emptyMission, "en").length > 0);
  assert.equal(F.normalizeAdtContract(null), null);
});

test("priority normalization preserves bands, chain tiers, and mission rollups", () => {
  const map = F.normalizeFeatureMap({
    generated_at_ms: 1000,
    missions: [
      {
        id: 1,
        text: "Core",
        priority_summary: {
          window_days: 30,
          p0_count: 1,
          p1_count: 0,
          p2_count: 1,
          chains: [{ chain: "main_chain", tier: "main", capabilities: 1, p0_count: 1, p1_count: 0, p2_count: 0, total_churn: 42, avg_priority: 80 }],
          top_hotspots: [{ path: "crates/spawn-cli/src/serve.rs", commits: 15 }],
        },
        features: [
          {
            id: "cap-a",
            title: "A",
            single_truth: { kind: "live", commit: "abc", proof_hash: "def", deploy_event: 1 },
            priority: {
              chain: "main",
              band: "P0",
              priority_score: 82,
              fatality_score: 85,
              heat_score: 80,
              blast_score: 75,
              churn_commits: 42,
              fan_in: 12,
              friction_hits: 1,
              unproven_penalty: 0,
              cross_repo: true,
            },
          },
          {
            id: "cap-b",
            title: "B",
            single_truth: { kind: "undefined" },
          },
        ],
      },
    ],
  });
  assert.equal(map.missions[0].priority_summary?.p0_count, 1);
  assert.equal(map.missions[0].features[0].priority?.band, "P0");
  assert.equal(map.missions[0].features[0].priority?.chain, "main");
  assert.equal(map.missions[0].features[0].priority?.cross_repo, true);
  assert.equal(map.missions[0].features[1].priority, null);
});

test("task evidence preserves squash landed_commit and GATE_EVIDENCE_GAP missing reason", () => {
  const map = F.normalizeFeatureMap({
    generated_at_ms: 2000,
    missions: [{
      id: 4, text: "Spawn",
      features: [{
        id: "cap-proof", title: "Proof", single_truth: { kind: "unproven", reason: "no proof" },
        evidence: {
          tasks_total: 2,
          tasks: [
            { id: 11, state: "landed", candidate: "aaaa1111bbbb2222", landed_commit: "cccc3333dddd4444", updated_at_ms: 1900 },
            { id: 12, state: "reported", candidate: "eeee5555", gate_gap: { event: 77, missing: "missing Test(cargo test)", at_ms: 1950 }, updated_at_ms: 1950 },
          ],
        },
      }],
    }],
  });
  const tasks = map.missions[0].features[0].evidence.tasks;
  assert.equal(tasks[0].candidate, "aaaa1111bbbb2222");
  assert.equal(tasks[0].landed_commit, "cccc3333dddd4444");
  assert.equal(tasks[0].gate_gap, null);
  assert.deepEqual(tasks[1].gate_gap, { event: 77, missing: "missing Test(cargo test)", at_ms: 1950 });
});
