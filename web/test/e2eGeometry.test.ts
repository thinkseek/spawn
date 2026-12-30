// The browser journeys' geometric invariants (web/e2e/geometry.mjs,
// docs/ui-blueprint.md Layer 4), checked without a browser.

import { existsSync, readFileSync, realpathSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { test } from "node:test";
import assert from "node:assert/strict";

import { VIEWPORTS } from "../e2e/cdp.mjs";
import {
  aboveFold,
  alignedRow,
  cardBoundaryEscapes,
  centerY,
  innerHorizontalOverflows,
  inside,
  noHorizontalOverflow,
  noneOverlap,
  overlapArea,
  requestsBetween,
  unobstructed,
} from "../e2e/geometry.mjs";
import { ALL_NAV_VIEWS } from "../src/navigation.ts";

const box = (x: number, y: number, width: number, height: number) => ({ x, y, width, height });

// Black-box web scenarios stage only web/ into a scratch tree and link
// node_modules back to the controller checkout. Resolve repository-level
// contracts from that checkout when the staged copy has no docs/ or scripts/.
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

test("a header row: centres within the tolerance align, a control 4 px off does not", () => {
  // The agent drawer at 1440×900: timeline button, esc, Close.
  const timeline = box(1238.9, 14, 99.3, 28);
  const esc = box(1346.1, 17.5, 33.9, 21);
  const close = box(1388, 12, 32, 32);
  assert.equal(centerY(esc), 28);
  assert.equal(alignedRow([timeline, esc, close]), true);
  assert.equal(alignedRow([timeline, box(1346, 21.5, 34, 21), close]), false);
  assert.equal(alignedRow([close]), true);
});

test("overlap: touching boxes share nothing, crossing ones share their intersection", () => {
  assert.equal(overlapArea(box(0, 0, 10, 10), box(10, 0, 10, 10)), 0);
  assert.equal(overlapArea(box(0, 0, 10, 10), box(5, 5, 10, 10)), 25);
  assert.equal(noneOverlap([box(0, 0, 10, 10), box(10, 0, 10, 10), box(20, 0, 5, 5)]), true);
  assert.equal(noneOverlap([box(0, 0, 10, 10), box(20, 0, 5, 5), box(9, 9, 2, 2)]), false);
});

test("inside: within its container (half a pixel of rounding), not one pixel past it", () => {
  const drawer = box(0, 0, 390, 844);
  assert.equal(inside(box(330, 12, 44, 44), drawer), true);
  assert.equal(inside(box(0, 0, 390.4, 844), drawer), true);
  assert.equal(inside(box(350, 12, 41, 44), drawer), false);
});

test("unobstructed: left of a right-docked inspector, above a bottom sheet, the whole canvas otherwise", () => {
  const canvas = box(261, 204, 1158, 683);
  assert.deepEqual(unobstructed(canvas, box(1019, 204, 400, 683)), box(261, 204, 758, 683));
  const phone = box(17, 317, 356, 523);
  assert.deepEqual(unobstructed(phone, box(17, 620, 356, 220)), box(17, 317, 356, 303));
  assert.deepEqual(unobstructed(canvas, null), canvas);
  // An overlay elsewhere on the page covers none of it.
  assert.deepEqual(unobstructed(canvas, box(0, 0, 100, 100)), canvas);
  // One that covers it all leaves nothing in view.
  assert.equal(unobstructed(canvas, box(0, 0, 2000, 2000)).width, 0);
});

test("above the fold: the whole box on the first screen", () => {
  const viewport = { width: 390, height: 844 };
  assert.equal(aboveFold(box(12, 700, 366, 80), viewport), true);
  assert.equal(aboveFold(box(12, 800, 366, 80), viewport), false);
  assert.equal(aboveFold(box(12, -10, 366, 80), viewport), false);
});

test("horizontal overflow: a pixel of rounding passes, a wider document does not", () => {
  assert.equal(noHorizontalOverflow({ scrollWidth: 391, innerWidth: 390 }), true);
  assert.equal(noHorizontalOverflow({ scrollWidth: 412, innerWidth: 390 }), false);
  assert.deepEqual(
    innerHorizontalOverflows([
      { label: "clean", scrollWidth: 720, clientWidth: 720 },
      { label: "scorecard-body", scrollWidth: 912, clientWidth: 720 },
    ]).map((c) => c.label),
    ["scorecard-body"],
  );
  assert.deepEqual(
    cardBoundaryEscapes([
      { label: "fits", childRight: 700, cardRight: 704 },
      { label: "table-blowout", childRight: 860, cardRight: 704 },
    ]).map((p) => p.label),
    ["table-blowout"],
  );
});

test("requests in a window: by path and time", () => {
  const log = [
    { path: "/api/fleet", at: 10 },
    { path: "/api/fleet", at: 20 },
    { path: "/api/attention", at: 20 },
    { path: "/api/fleet", at: 30 },
  ];
  assert.equal(requestsBetween(log, /^\/api\/fleet$/).length, 3);
  assert.equal(requestsBetween(log, /^\/api\/fleet$/, 15, 30).length, 1);
});

test("Feature Map UI contract: every web UI capability is contained and verified by cap-web-e2e-journeys", () => {
  const reg = JSON.parse(readFileSync(repoUrl("docs/feature-map/registry.json"), "utf8"));
  const byId = new Map<string, {
    id: string;
    parent?: string;
    relations?: Array<{ kind: string; target: string; label?: string }>;
    provenance?: { tests?: string[] };
  }>(reg.features.map((f: { id: string }) => [f.id, f]));

  const domain = byId.get("domain-dashboard-web");
  const e2e = byId.get("cap-web-e2e-journeys");
  assert.ok(domain && e2e, "domain-dashboard-web and cap-web-e2e-journeys must exist in registry.json");

  const contained = new Set((domain.relations ?? []).filter((r) => r.kind === "contains").map((r) => r.target));
  for (const node of byId.values()) {
    if (node.parent === "domain-dashboard-web") {
      assert.ok(contained.has(node.id), `domain-dashboard-web missing contains relation for ${node.id}`);
    }
  }

  const verified = new Map(
    (e2e.relations ?? [])
      .filter((r) => r.kind === "verifies")
      .map((r) => [r.target, (r.label ?? "").trim()]),
  );
  const mustVerify = [
    ...[...byId.values()]
      .filter((n) => n.parent === "domain-dashboard-web" && n.id !== "cap-web-e2e-journeys" && n.id !== "cap-serve-http-api")
      .map((n) => n.id),
    "cap-agent-grading",
    "cap-node-registry",
  ];
  for (const id of mustVerify) {
    assert.ok(verified.get(id), `Feature Map contract gap: cap-web-e2e-journeys missing verifies edge with label for ${id}`);
    const tests = byId.get(id)?.provenance?.tests ?? [];
    assert.ok(tests.length > 0, `Feature Map contract gap: ${id} has empty provenance.tests`);
  }
});

test("Feature Map UI contract: every primary SPA route and viewport is covered by both journeys.mjs and verify-live-ui.mjs", () => {
  const journeysSrc = readFileSync(new URL("../e2e/journeys.mjs", import.meta.url), "utf8");
  const liveUiSrc = readFileSync(repoUrl("scripts/verify-live-ui.mjs"), "utf8");

  const requiredHashes = [
    ...ALL_NAV_VIEWS.map((v) => `#/${v}`),
    "#/show",
    "#/features/coverage",
    "#/settings/policies",
  ];
  for (const hash of requiredHashes) {
    assert.ok(journeysSrc.includes(hash), `web/e2e/journeys.mjs missing route coverage for ${hash}`);
    assert.ok(liveUiSrc.includes(hash), `scripts/verify-live-ui.mjs missing route coverage for ${hash}`);
  }
  for (const vp of ["desktop", "narrow", "tablet", "mobile"] as const) {
    assert.ok(vp in VIEWPORTS, `web/e2e/cdp.mjs missing viewport ${vp}`);
  }
  for (const needle of ['name: "desktop"', 'name: "tablet"', 'name: "mobile"', "innerOverflows", "cardEscapes", "readyMatched"]) {
    assert.ok(liveUiSrc.includes(needle), `scripts/verify-live-ui.mjs missing contract guard ${needle}`);
  }
});
