import assert from "node:assert/strict";
import { test } from "node:test";

import { readFileSync } from "node:fs";

import {
  featureTruthSummaryFor,
  filterPurityFindings,
  filterTruthFindings,
  isEnforcedTruthFinding,
  normalizeFeatureTruth,
  parseFeatureTruthResponse,
  truthUrl,
  truthVerdict,
} from "../src/featureCoverage.ts";
import {
  EMPTY_KEYED_TRUTH,
  keyedTruthForMission,
  keyedTruthSettled,
  readFeatureTruth,
  visibleTruthRead,
  type KeyedTruthRead,
  type TruthRead,
} from "../src/featuresApi.ts";

function sampleTruthPayload(overrides: Record<string, unknown> = {}) {
  return {
    schema_version: 1,
    project: "Spawn",
    root: "/repo",
    registry_path: "/repo/docs/feature-map/registry.json",
    git_head: "96b2f5ca61032da4eb4e353ec8b71578e0180214",
    today: "2026-11-26",
    projection: {
      file_edges: 20,
      structural: 2,
      unowned: 1,
      internal: 10,
      hierarchy: 3,
      declared: 3,
      implied: 1,
      undeclared: 2,
    },
    counts: {
      error: 1,
      warn: 2,
      info: 1,
      waived: 1,
      enforced_violations: 1,
      under_declared: 1,
      implied_only: 1,
      test_only_undeclared: 1,
      ghost: 0,
      inverted: 0,
      unverifiable: 0,
      static_cycle: 1,
      basis_without_note: 0,
      kernel_leak: 0,
      entrypoint_imported: 0,
      waiver_unused: 0,
      by_code: {
        under_declared: 1,
        implied_only: 1,
        test_only_undeclared: 1,
        static_cycle: 1,
      },
    },
    findings: [
      {
        code: "under_declared",
        severity: "error",
        waived: false,
        from_any_of: ["cap-a"],
        to_any_of: ["cap-b"],
        evidence_total: 2,
        evidence: [
          {
            from: "crates/spawn-cli/src/a.rs",
            to: "crates/spawn-core/src/b.rs",
            kind: "use",
            scope: "prod",
            line: 14,
            precision: "item",
          },
        ],
        fix: "add depends_on cap-b on cap-a",
      },
      {
        code: "implied_only",
        severity: "warn",
        waived: false,
        from_any_of: ["cap-a"],
        to_any_of: ["cap-c"],
        evidence_total: 1,
        evidence: [
          {
            from: "crates/spawn-cli/src/a.rs",
            to: "crates/spawn-core/src/c.rs",
            kind: "use",
            scope: "prod",
            line: 22,
            precision: "item",
          },
        ],
        fix: "declare direct depends_on or route through cap-b",
      },
      {
        code: "test_only_undeclared",
        severity: "info",
        waived: true,
        from_any_of: ["cap-d"],
        to_any_of: ["cap-b"],
        evidence_total: 1,
        evidence: [
          {
            from: "web/test/foo.test.ts",
            to: "web/src/bar.ts",
            kind: "import",
            scope: "test",
            line: 3,
            precision: "item",
          },
        ],
        fix: "test-only edge; optional depends_on",
      },
      {
        code: "static_cycle",
        severity: "warn",
        waived: false,
        features: ["cap-x", "cap-y"],
        evidence_total: 0,
        evidence: [],
        fix: "break cycle between cap-x and cap-y",
      },
    ],
    purity: {
      schema_version: 1,
      clean: false,
      counts: {
        error: 1,
        warn: 0,
        by_code: {
          domain_direct_files: 1,
        },
      },
      findings: [
        {
          code: "domain_direct_files",
          severity: "error",
          feature_id: "dom-bad",
          detail: "domain root owns 1 file(s) directly",
          sample_paths: ["crates/spawn-cli/src/main.rs"],
          fix: "move files from this domain root into child capability nodes",
        },
      ],
    },
    graph: {
      units: 7,
      files: 120,
      edges: 400,
      diagnostics: 0,
    },
    ...overrides,
  };
}

test("truthUrl builds scoped URLs cleanly", () => {
  assert.equal(truthUrl(), "/api/features/truth");
  assert.equal(truthUrl({ mission: null, project: null }), "/api/features/truth");
  assert.equal(truthUrl({ mission: 4 }), "/api/features/truth?mission=4");
  assert.equal(truthUrl({ project: "My Project" }), "/api/features/truth?project=My%20Project");
  assert.equal(truthUrl({ project: "   " }), "/api/features/truth");
  assert.equal(truthUrl({ mission: 4, project: "Ignored" }), "/api/features/truth?mission=4");
});

test("parseFeatureTruthResponse parses valid payloads and rejects malformed responses", () => {
  const parsed = parseFeatureTruthResponse(sampleTruthPayload());
  assert.equal(parsed.project, "Spawn");
  assert.equal(parsed.counts.under_declared, 1);
  assert.equal(parsed.counts.enforced_violations, 1);
  assert.equal(parsed.enforced_violations.length, 1);
  assert.equal(isEnforcedTruthFinding(parsed.findings[0]), true);
  assert.equal(isEnforcedTruthFinding(parsed.findings[1]), false);
  assert.equal(parsed.purity.clean, false);
  assert.equal(parsed.purity.findings.length, 1);

  assert.throws(() => parseFeatureTruthResponse(null), /JSON object/);
  assert.throws(() => parseFeatureTruthResponse({}), /schema_version/);
  assert.throws(
    () => parseFeatureTruthResponse({ schema_version: 1, counts: {} }),
    /findings array/,
  );
  assert.throws(
    () => parseFeatureTruthResponse({ schema_version: 1, counts: {}, findings: [], purity: {} }),
    /purity/,
  );
});

test("normalizeFeatureTruth fills derived counts when fields are omitted", () => {
  const normalized = normalizeFeatureTruth({
    schema_version: 1,
    counts: {},
    findings: [
      {
        code: "ghost",
        severity: "error",
        waived: false,
        from_any_of: ["cap-g"],
        to_any_of: ["cap-h"],
        evidence: [],
        fix: "remove ghost depends_on",
      },
    ],
    purity: {
      counts: { error: 0, warn: 0 },
      findings: [],
    },
  });
  assert.equal(normalized.counts.ghost, 1);
  assert.equal(normalized.counts.enforced_violations, 1);
  assert.equal(normalized.enforced_violations.length, 1);
  assert.equal(normalized.purity.clean, true);
});

test("filterTruthFindings and filterPurityFindings filter by severity, code, waived, and query", () => {
  const data = parseFeatureTruthResponse(sampleTruthPayload());

  assert.equal(filterTruthFindings(data.findings, {}).length, 4);
  assert.equal(filterTruthFindings(data.findings, { includeWaived: false }).length, 3);
  assert.equal(filterTruthFindings(data.findings, { severity: "error" }).length, 1);
  assert.equal(filterTruthFindings(data.findings, { code: "static_cycle" }).length, 1);
  assert.equal(filterTruthFindings(data.findings, { query: "cap-c" }).length, 1);
  assert.equal(filterTruthFindings(data.findings, { query: "foo.test.ts" }).length, 1);
  assert.equal(
    filterTruthFindings(data.findings, { includeWaived: false, query: "foo.test.ts" }).length,
    0,
  );

  assert.equal(filterPurityFindings(data.purity.findings, { severity: "error" }).length, 1);
  assert.equal(filterPurityFindings(data.purity.findings, { severity: "warn" }).length, 0);
  assert.equal(filterPurityFindings(data.purity.findings, { query: "main.rs" }).length, 1);
});

test("featureTruthSummaryFor summarizes findings for one feature and degrades cleanly on null", () => {
  const data = parseFeatureTruthResponse(sampleTruthPayload());

  assert.equal(featureTruthSummaryFor(null, "cap-a"), null);

  const summaryA = featureTruthSummaryFor(data, "cap-a");
  assert.ok(summaryA);
  assert.equal(summaryA.status, "error");
  assert.equal(summaryA.truthErrors, 1);
  assert.equal(summaryA.truthWarnings, 1);
  assert.equal(summaryA.enforcedViolations, 1);
  assert.equal(summaryA.truthFindings.length, 2);

  const summaryX = featureTruthSummaryFor(data, "cap-x");
  assert.ok(summaryX);
  assert.equal(summaryX.status, "warn");
  assert.equal(summaryX.truthWarnings, 1);

  const summaryDom = featureTruthSummaryFor(data, "dom-bad");
  assert.ok(summaryDom);
  assert.equal(summaryDom.status, "error");
  assert.equal(summaryDom.purityErrors, 1);

  const summaryClean = featureTruthSummaryFor(data, "cap-unrelated");
  assert.ok(summaryClean);
  assert.equal(summaryClean.status, "clean");
});

/** `/api/features/truth` as gcp-edge answered it on 11-30: no source tree, so
 * 0 code units analysed, 262 files, every relation `unverifiable` (info). */
function vacuousTruthPayload() {
  const unverifiable = (from: string, to: string) => ({
    code: "unverifiable",
    severity: "info",
    waived: false,
    from_any_of: [from],
    to_any_of: [to],
    evidence: [],
    evidence_total: 0,
    fix: "one side owns no analyzed source file: give the relation a basis (runtime, data, build or process) and a note",
  });
  return sampleTruthPayload({
    counts: {
      error: 0,
      warn: 0,
      info: 2,
      waived: 0,
      enforced_violations: 0,
      under_declared: 0,
      implied_only: 0,
      test_only_undeclared: 0,
      ghost: 0,
      inverted: 0,
      unverifiable: 2,
      static_cycle: 0,
      basis_without_note: 0,
      kernel_leak: 0,
      entrypoint_imported: 0,
      waiver_unused: 0,
      by_code: { unverifiable: 2 },
    },
    enforced_violations: [],
    findings: [
      unverifiable("cap-agent-grading", "cap-bridge-events"),
      unverifiable("cap-agent-grading", "cap-mission-dispatch"),
    ],
    purity: { schema_version: 1, clean: true, counts: { error: 0, warn: 0, by_code: {} }, findings: [] },
    graph: { units: 0, files: 262, edges: 1230, diagnostics: 0 },
  });
}

test("a report over zero code units checked nothing: never a match, and no per-card summary", () => {
  const vacuous = parseFeatureTruthResponse(vacuousTruthPayload());
  assert.deepEqual(truthVerdict(vacuous), { kind: "unchecked" });
  assert.equal(featureTruthSummaryFor(vacuous, "cap-agent-grading"), null);

  // The same counts over analysed code are a match.
  const analysed = parseFeatureTruthResponse({
    ...vacuousTruthPayload(),
    findings: [],
    counts: { ...vacuousTruthPayload().counts, info: 0, unverifiable: 0, by_code: {} },
    graph: { units: 40, files: 262, edges: 1230, diagnostics: 0 },
  });
  assert.deepEqual(truthVerdict(analysed), { kind: "match" });

  // Violations and warnings stand whatever was analysed.
  const sample = parseFeatureTruthResponse(sampleTruthPayload());
  assert.deepEqual(truthVerdict(sample), { kind: "violations", count: 1 });
  const warned = parseFeatureTruthResponse(
    sampleTruthPayload({
      counts: { ...sampleTruthPayload().counts, enforced_violations: 0 },
      enforced_violations: [],
      graph: { units: 0, files: 3, edges: 2, diagnostics: 0 },
    }),
  );
  assert.deepEqual(truthVerdict(warned), { kind: "warnings", count: 2 });
});

test("the Coverage tab's badge is the verdict's, so zero analysed units never read green", () => {
  const panel = readFileSync(
    new URL("../src/components/features/DependencyTruthPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.match(panel, /const verdict = truthVerdict\(data\);/);
  assert.match(panel, /Not checked: 0 code units analysed/);
  assert.doesNotMatch(panel, /counts\.enforced_violations === 0 && counts\.warn === 0/);
});

test("the map's truth read says why it is unavailable instead of dropping it, and rethrows an abort", async () => {
  const signal = new AbortController().signal;
  const refused: typeof import("../src/api.ts").readApi = () =>
    Promise.reject(
      new Error(
        "HTTP 409: the feature registry on this deployment is read-only, so the association was not saved",
      ),
    );
  assert.deepEqual(await readFeatureTruth(signal, 4, refused), {
    kind: "unavailable",
    reason:
      "HTTP 409: the feature registry on this deployment is read-only, so the association was not saved",
  });
  const served: typeof import("../src/api.ts").readApi = (url, _signal, normalize) => {
    assert.equal(url, "/api/features/truth?mission=4");
    return Promise.resolve(normalize(vacuousTruthPayload()));
  };
  const loaded = await readFeatureTruth(signal, 4, served);
  assert.equal(loaded.kind, "loaded");
  const aborted: typeof import("../src/api.ts").readApi = () =>
    Promise.reject(new DOMException("The operation was aborted.", "AbortError"));
  await assert.rejects(readFeatureTruth(signal, 4, aborted), { name: "AbortError" });
});

test("keyed truth slot clears the previous mission's report on switch and tracks settlement", () => {
  const report4 = parseFeatureTruthResponse(sampleTruthPayload());
  const loaded4: TruthRead = { kind: "loaded", truth: report4 };
  const unavailable5: TruthRead = { kind: "unavailable", reason: "truth endpoint 503" };

  // The empty initial slot shows nothing for every mission.
  assert.equal(visibleTruthRead(EMPTY_KEYED_TRUTH, 4), null);
  assert.equal(keyedTruthSettled(EMPTY_KEYED_TRUTH, 4), false);

  // Mission 4's settled read is visible and settled only for mission 4.
  const keyed4 = keyedTruthForMission(4, loaded4);
  assert.equal(visibleTruthRead(keyed4, 4), loaded4);
  assert.equal(keyedTruthSettled(keyed4, 4), true);
  assert.equal(visibleTruthRead(keyed4, null), null);

  // Switch to mission 5 with no peek cache while its fetch is in flight:
  // the slot is re-keyed to 5 carrying no read. On the switch frame the
  // derived read is null for the active mission AND the old mission's read
  // can no longer be reached — the stale banner/report is cleared.
  const switchingTo5 = keyedTruthForMission(5, null);
  assert.equal(visibleTruthRead(switchingTo5, 5), null);
  assert.equal(visibleTruthRead(switchingTo5, 4), null);
  assert.equal(keyedTruthSettled(switchingTo5, 5), false);

  // The view's own truthData derivation (loaded report only) is the
  // mission's report before the switch and empty on the switch frame.
  const truthDataFor = (keyed: KeyedTruthRead, missionId: number | null) => {
    const read = visibleTruthRead(keyed, missionId);
    return read?.kind === "loaded" ? read.truth : null;
  };
  assert.equal(truthDataFor(keyed4, 4), report4);
  assert.equal(truthDataFor(switchingTo5, 5), null);

  // Mission 5 settles unavailable: the note is visible and settled for 5,
  // while the new slot never exposes mission 4's read.
  const keyed5 = keyedTruthForMission(5, unavailable5);
  assert.deepEqual(visibleTruthRead(keyed5, 5), unavailable5);
  assert.equal(keyedTruthSettled(keyed5, 5), true);
  assert.equal(visibleTruthRead(keyed5, 4), null);

  // A peek-hydrated loaded read for the newly active mission is visible at
  // once and counts as settled (the #378 hydration path).
  const keyed5Cached = keyedTruthForMission(5, { kind: "loaded", truth: report4 });
  assert.equal(truthDataFor(keyed5Cached, 5), report4);
  assert.equal(keyedTruthSettled(keyed5Cached, 5), true);

  // The page-wide (null mission) slot is keyed independently of missions.
  const keyedAll = keyedTruthForMission(null, loaded4);
  assert.equal(visibleTruthRead(keyedAll, null), loaded4);
  assert.equal(visibleTruthRead(keyedAll, 4), null);
});

test("FeatureMapView keys truth state by mission so a switch cannot paint stale truth", () => {
  const view = readFileSync(
    new URL("../src/components/features/FeatureMapView.tsx", import.meta.url),
    "utf8",
  );
  // The state is the mission-keyed slot, initialized empty...
  assert.match(view, /useState<KeyedTruthRead>\(EMPTY_KEYED_TRUTH\)/);
  // ...the visible read is derived for the active mission on every render...
  assert.match(view, /const truthRead = visibleTruthRead\(truthKeyed, missionId\);/);
  // ...and both updates re-key the slot to the mission the read is for:
  // the synchronous peek hydration and the settled fetch result.
  assert.match(view, /setTruthKeyed\(\s*keyedTruthForMission\(\s*missionId,/);
  assert.match(view, /setTruthKeyed\(keyedTruthForMission\(missionId, next\)\)/);
  // The old single-slot state that survived a mission switch is gone.
  assert.doesNotMatch(view, /useState<TruthRead \| null>\(null\)/);
  // #378 peek hydration and the abort-safe read/cleanup remain wired.
  assert.match(view, /peekFeatureTruth\(missionId\)/);
  // Scenario 4/5: the view goes through the truth_supported-gated loader so
  // a non-code mission (Mission #2 Media) never issues the 400 truth fetch;
  // the supported branch still passes the abort controller to the reader.
  assert.match(view, /loadMissionTruth\(\s*controller\.signal,/);
  assert.match(view, /truth_supported !== false/);
  assert.match(view, /kind: "unsupported"/);
  assert.match(view, /return \(\) => controller\.abort\(\);/);
});
