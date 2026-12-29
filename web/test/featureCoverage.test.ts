// S2C folded feature-coverage/truth contract (Rust registry anchor path).
// Strict normalizers, accounting identities, selection state, scope epochs,
// truth verdicts/filters and label tables — driven by the locked contract
// fixture plus small synthetic reports.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  accountingIdentitiesHold, canSubmitWildFileAssociation, consistencyIssueCount,
  featureAssociatedFiles, fileAssociatedFeatures, filterTruthFindings, filterPurityFindings,
  initialWildFileSelection, isCurrentCoverageScope, isEnforcedTruthFinding,
  isRegistryReadOnlyRefusal, isScanClean, nextCoverageScope, normalizeCoverageProjects,
  normalizeScanReport, parseFeatureCoverageResponse, parseFeatureTruthResponse,
  registryReadOnlyNotice, toggleWildFileSelection, truthVerdict, truthCodeLabel, purityCodeLabel,
  coverageUrl, INITIAL_COVERAGE_SCOPE, REGISTRY_READ_ONLY_CODE,
} from "../src/featureCoverage.ts";
import { formatBytes } from "../src/validated.ts";

const fixture = JSON.parse(readFileSync(new URL("./fixtures/feature-contract.json", import.meta.url), "utf8"));

test("locked coverage fixture parses clean and satisfies identities", () => {
  const cov = parseFeatureCoverageResponse(fixture.coverage_response);
  assert.equal(cov.root, "<spawn-root>");
  assert.equal(cov.report.counts.unassociated_wild, 0);
  assert.equal(cov.report.counts.stale_references, 0);
  assert.equal(isScanClean(cov.report), true);
  assert.equal(accountingIdentitiesHold(cov.report), true);
  assert.equal(consistencyIssueCount(cov.report.consistency), 0);
});

test("locked truth fixture reports zero enforced violations and clean purity", () => {
  const truth = parseFeatureTruthResponse(fixture.truth_response);
  assert.equal(truth.schema_version, 1);
  assert.equal(truth.counts.enforced_violations, 0);
  assert.equal(truth.purity.clean, true);
  assert.ok(["match", "unchecked", "warnings", "violations"].includes(truthVerdict(truth).kind));
});

test("formatBytes humanizes sizes", () => {
  assert.equal(formatBytes(0, 1024), "0 B");
  assert.match(formatBytes(1024, 1024), /1(\.0)? ?KiB/);
  assert.match(formatBytes(1024 * 1024, 1024), /MiB/);
});

test("coverageUrl encodes mission and path", () => {
  assert.equal(coverageUrl("/api/features/coverage", null), "/api/features/coverage");
  assert.match(coverageUrl("/api/features/coverage", 3), /mission=3/);
});

test("coverage scope epoch is monotonic and stale-safe", () => {
  const a = INITIAL_COVERAGE_SCOPE;
  const b = nextCoverageScope(a, 1);
  assert.equal(b.mission, 1);
  assert.equal(isCurrentCoverageScope(b, b), true);
  assert.equal(isCurrentCoverageScope(b, a), false);
  assert.equal(isCurrentCoverageScope(a, b), false);
});

test("wild-file selection toggle and submit gate", () => {
  const sel = initialWildFileSelection();
  assert.deepEqual(sel, []);
  const one = toggleWildFileSelection(sel, "a.ts");
  assert.deepEqual(one, ["a.ts"]);
  assert.deepEqual(toggleWildFileSelection(one, "a.ts"), []);
  assert.equal(canSubmitWildFileAssociation([], false, true), false);
  assert.equal(canSubmitWildFileAssociation(["a.ts"], false, true), true);
  assert.equal(canSubmitWildFileAssociation(["a.ts"], true, true), false);
  assert.equal(canSubmitWildFileAssociation(["a.ts"], false, false), false);
});

test("registry read-only refusal is classified and noticed", () => {
  assert.equal(isRegistryReadOnlyRefusal(409, { code: REGISTRY_READ_ONLY_CODE }), true);
  assert.equal(isRegistryReadOnlyRefusal(403, { code: REGISTRY_READ_ONLY_CODE }), false);
  assert.equal(isRegistryReadOnlyRefusal(409, { code: "other" }), false);
  assert.ok(registryReadOnlyNotice({ registry_writable: false, read_only_reason: null }));
  assert.equal(registryReadOnlyNotice({ registry_writable: true, read_only_reason: null }), null);
});

test("file/feature association indexes", () => {
  const report = { bidirectional_index: { file_to_features: { "a.ts": ["cap-a"], "b.ts": ["cap-a", "cap-b"] }, feature_to_files: { "cap-a": ["a.ts", "b.ts"], "cap-b": ["b.ts"] } } } as never;
  assert.deepEqual(fileAssociatedFeatures(report, "b.ts"), ["cap-a", "cap-b"]);
  assert.deepEqual(featureAssociatedFiles(report, "cap-a"), ["a.ts", "b.ts"]);
  assert.deepEqual(fileAssociatedFeatures(report, "nope.ts"), []);
});

test("coverage indexes ignore Object.prototype keys", () => {
  const report = { bidirectional_index: { file_to_features: { "a.ts": ["cap-a"] }, feature_to_files: { "cap-a": ["a.ts"] } }, counts: { covered: 1, unassociated_wild: 0, in_scope: 1, explicit_exclusions: 1, total_seen: 2, stale_references: 0 }, unassociated_files: [], stale_references: [], excluded_files: [{ path: "constructor" }] } as never;
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    assert.deepEqual(fileAssociatedFeatures(report, key), []); assert.deepEqual(featureAssociatedFiles(report, key), []);
  }
  assert.equal(accountingIdentitiesHold(report), true);
});

test("truth/purity filters and code labels are total", () => {
  const truth = parseFeatureTruthResponse(fixture.truth_response);
  assert.ok(Array.isArray(filterTruthFindings(truth.findings ?? [], "enforced")));
  assert.ok(Array.isArray(filterPurityFindings(truth.purity?.findings ?? [], "error")));
  assert.equal(
    isEnforcedTruthFinding({ code: "under_declared", severity: "error", waived: false } as never),
    true,
  );
  assert.equal(
    isEnforcedTruthFinding({ code: "under_declared", severity: "error", waived: true } as never),
    false,
  );
  for (const code of ["under_declared", "static_cycle", "other"]) assert.ok(truthCodeLabel(code, "en"));
  for (const code of ["orphan_intent", "other"]) assert.ok(purityCodeLabel(code, "en"));
  for (const code of ["constructor", "toString", "__proto__", "hasOwnProperty"]) {
    assert.equal(truthCodeLabel(code), code);
    assert.equal(purityCodeLabel(code), code);
  }
});

test("coverage projects normalize defensively", () => {
  assert.deepEqual(normalizeCoverageProjects(null), []);
  assert.ok(Array.isArray(normalizeCoverageProjects([{ id: "p", name: "P" }])));
  const emptyScan = normalizeScanReport({});
  assert.equal(emptyScan.counts.covered, 0);
  assert.equal(emptyScan.counts.total_seen, 0);
  assert.throws(() => parseFeatureCoverageResponse(null), /expected a JSON object/);
  assert.throws(() => parseFeatureCoverageResponse({ report: {} }), /missing features array/);
});
