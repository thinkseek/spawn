// The page-switch memory soak's verdict (web/e2e/memory.mjs, #624), checked
// without a browser; the soak itself is web/e2e/memorySoak.mjs.
import assert from "node:assert/strict";
import { test } from "node:test";

import { SOAK_BUDGET, SOAK_ROUTE, soakBreaches, soakSummary } from "../e2e/memory.mjs";

const baseline = { heapUsed: 6 * 1024 * 1024, nodes: 500, listeners: 200, elements: 400 };

test("the soak visits Home, Projects, Chat, Automation and Settings, in that order", () => {
  assert.deepEqual(
    SOAK_ROUTE.map((step) => step.view),
    ["fleet", "missions", "agents", "automation", "settings"],
  );
  assert.deepEqual(
    SOAK_ROUTE.map((step) => step.label),
    ["首页", "项目", "对话", "自动化", "设置"],
  );
});

test("a return to baseline, or anything within budget or below it, is no breach", () => {
  assert.deepEqual(soakBreaches(baseline, baseline), []);
  const atLimit = {
    heapUsed: baseline.heapUsed + SOAK_BUDGET.heapBytes,
    nodes: baseline.nodes + SOAK_BUDGET.nodes,
    listeners: baseline.listeners + SOAK_BUDGET.listeners,
    elements: baseline.elements + SOAK_BUDGET.elements,
  };
  assert.deepEqual(soakBreaches(baseline, atLimit), []);
  assert.deepEqual(soakBreaches(baseline, { heapUsed: 0, nodes: 0, listeners: 0, elements: 0 }), []);
});

test("each measure over its budget is its own breach", () => {
  const leaked = {
    heapUsed: baseline.heapUsed + SOAK_BUDGET.heapBytes + 1,
    nodes: baseline.nodes + 400,
    listeners: baseline.listeners,
    elements: baseline.elements + SOAK_BUDGET.elements + 1,
  };
  assert.deepEqual(soakBreaches(baseline, leaked), [
    { kind: "over_budget", measure: "heapBytes", delta: SOAK_BUDGET.heapBytes + 1, limit: SOAK_BUDGET.heapBytes },
    { kind: "over_budget", measure: "nodes", delta: 400, limit: SOAK_BUDGET.nodes },
    { kind: "over_budget", measure: "elements", delta: SOAK_BUDGET.elements + 1, limit: SOAK_BUDGET.elements },
  ]);
});

test("the summary names every measure with its delta and limit", () => {
  const final = { heapUsed: baseline.heapUsed + 1024 * 1024, nodes: 498, listeners: 200, elements: 401 };
  const text = soakSummary(baseline, final, 10, { heapBytes: 2 * 1024 * 1024, nodes: 300, listeners: 30, elements: 30 });
  assert.equal(
    text,
    [
      "memory soak: 10 rounds of fleet -> missions -> agents -> automation -> settings",
      "  js heap   6.00 MiB -> 7.00 MiB (+1.00 MiB, limit +2.00 MiB)",
      "  dom nodes 500 -> 498 (-2, limit +300)",
      "  listeners 200 -> 200 (+0, limit +30)",
      "  elements  400 -> 401 (+1, limit +30)",
    ].join("\n"),
  );
});
