// The browser journeys' geometric invariants (web/e2e/geometry.mjs,
// docs/ui-blueprint.md Layer 4), checked without a browser.

import { test } from "node:test";
import assert from "node:assert/strict";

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

const box = (x: number, y: number, width: number, height: number) => ({ x, y, width, height });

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
