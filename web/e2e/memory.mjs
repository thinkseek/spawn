// The page-switch memory soak's budget and verdict (#624), as pure functions
// of the samples the browser takes (web/e2e/memorySoak.mjs), so
// web/test/e2eMemory.test.ts checks them without a browser.
//
// A sample is taken after two forced major GCs (HeapProfiler.collectGarbage):
//   heapUsed   - JSHeapUsedSize, bytes (Performance.getMetrics)
//   nodes      - DOM nodes alive in the renderer, attached or not (Nodes)
//   listeners  - JS event listeners (JSEventListeners)
//   elements   - elements in the document (document.getElementsByTagName("*"))

/** The views one round visits, in order, with their sidebar label (zh). */
export const SOAK_ROUTE = Object.freeze([
  Object.freeze({ view: "fleet", label: "首页" }),
  Object.freeze({ view: "missions", label: "项目" }),
  Object.freeze({ view: "agents", label: "对话" }),
  Object.freeze({ view: "automation", label: "自动化" }),
  Object.freeze({ view: "settings", label: "设置" }),
]);

/** Rounds before the baseline (lazy chunks, caches and pools filled) and
 * rounds measured against it. */
export const SOAK_WARMUP_ROUNDS = 4;
export const SOAK_ROUNDS = 10;

/** What the measured rounds may add over the baseline, back on the start
 * view after GC. Calibrated A/A on headless Chromium (N252, 2026-12-08): a
 * second baseline with no switching moved the heap by ~0.26 MiB and nodes,
 * listeners and elements by 0; across repeated soaks of an unchanged tree the
 * heap settles (+1.12 MiB after 4 rounds, then +0.41 MiB over the next 16,
 * the polled data the views keep) and nodes, listeners and elements came
 * back exactly (+0). Each limit sits well above that spread and well below
 * what one view left mounted, or one listener per switch, adds over
 * SOAK_ROUNDS. */
export const SOAK_BUDGET = Object.freeze({
  heapBytes: 2 * 1024 * 1024,
  nodes: 300,
  listeners: 30,
  elements: 30,
});

/** One measure that went over its budget. */
export function soakBreaches(baseline, final, budget = SOAK_BUDGET) {
  const breaches = [];
  const check = (measure, delta, limit) => {
    if (delta > limit) breaches.push({ kind: "over_budget", measure, delta, limit });
  };
  check("heapBytes", final.heapUsed - baseline.heapUsed, budget.heapBytes);
  check("nodes", final.nodes - baseline.nodes, budget.nodes);
  check("listeners", final.listeners - baseline.listeners, budget.listeners);
  check("elements", final.elements - baseline.elements, budget.elements);
  return breaches;
}

const mib = (bytes) => `${(bytes / 1024 / 1024).toFixed(2)} MiB`;
const signed = (n, fmt = String) => (n >= 0 ? `+${fmt(n)}` : `-${fmt(-n)}`);

/** One line per measure: baseline -> final (delta, limit). */
export function soakSummary(baseline, final, rounds, budget = SOAK_BUDGET) {
  return [
    `memory soak: ${rounds} rounds of ${SOAK_ROUTE.map((step) => step.view).join(" -> ")}`,
    `  js heap   ${mib(baseline.heapUsed)} -> ${mib(final.heapUsed)} (${signed(final.heapUsed - baseline.heapUsed, mib)}, limit +${mib(budget.heapBytes)})`,
    `  dom nodes ${baseline.nodes} -> ${final.nodes} (${signed(final.nodes - baseline.nodes)}, limit +${budget.nodes})`,
    `  listeners ${baseline.listeners} -> ${final.listeners} (${signed(final.listeners - baseline.listeners)}, limit +${budget.listeners})`,
    `  elements  ${baseline.elements} -> ${final.elements} (${signed(final.elements - baseline.elements)}, limit +${budget.elements})`,
  ].join("\n");
}
