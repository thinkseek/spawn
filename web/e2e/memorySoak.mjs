// The page-switch memory soak (#624): one desktop tab of a real headless
// Chrome/Chromium (cdp.mjs) against the built UI and the fixture server
// (live stream included), switching Home (fleet) -> Projects (missions) ->
// Chat (agents) -> Automation -> Settings through the sidebar, round after round. After the warm-up rounds
// and after the measured ones, two forced major GCs, then the JS heap, the
// renderer's DOM nodes, the JS event listeners and the document's elements
// are sampled; what the measured rounds left behind must stay within
// SOAK_BUDGET (memory.mjs). A second baseline taken with no switching (A/A)
// is printed beside it as the noise floor. Run by scripts/web-e2e.sh:
//
//   node --test --test-concurrency=1 web/e2e/memorySoak.mjs
//
// Like journeys.mjs it is not a `*.test.mjs` under web/test/, so a host
// without a browser runs the pure tests only (web/test/e2eMemory.test.ts).
import assert from "node:assert/strict";
import { after, before, test } from "node:test";

import { VIEWPORTS, findChrome, launchBrowser } from "./cdp.mjs";
import { startFixtureServer } from "./fixture-server.mjs";
import { SOAK_ROUNDS, SOAK_ROUTE, SOAK_WARMUP_ROUNDS, soakBreaches, soakSummary } from "./memory.mjs";

const chrome = findChrome();
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

let browser = null;
let server = null;

before(async () => {
  if (!chrome) return;
  server = await startFixtureServer({ dist: process.env.SPAWN_WEB_E2E_DIST || undefined });
  browser = await launchBrowser({ binary: chrome });
});

after(async () => {
  await server?.close();
  await browser?.close();
});

async function visit(page, { view, label }) {
  await page.click({ text: label, selector: "aside nav button", exact: false });
  await page.waitFor((want) => location.hash.startsWith(`#/${want}`), { what: `#/${view}` }, view);
  await page.waitFor(
    (want) => document.querySelector("aside nav button[aria-current=page]")?.innerText.split("\n")[0].trim() === want,
    { what: `${label} is current` },
    label,
  );
  await page.waitFor(() => document.querySelector("main [aria-busy=true]") === null, { what: `${view} loaded`, timeout: 10_000 });
  await sleep(250);
}

async function round(page) {
  for (const step of SOAK_ROUTE) await visit(page, step);
}

/** Back on the start view, settled, after two major GCs. */
async function sample(page) {
  await sleep(500);
  await page.frames(2);
  await page.send("HeapProfiler.collectGarbage");
  await page.send("HeapProfiler.collectGarbage");
  const { metrics } = await page.send("Performance.getMetrics");
  const metric = (name) => metrics.find((m) => m.name === name)?.value ?? Number.NaN;
  const elements = await page.evaluate(() => document.getElementsByTagName("*").length);
  return {
    heapUsed: metric("JSHeapUsedSize"),
    nodes: metric("Nodes"),
    listeners: metric("JSEventListeners"),
    elements,
  };
}

test("memory soak: Home -> Projects -> Chat -> Automation -> Settings returns to its baseline after GC", { skip: chrome ? false : "no Chrome or Chromium on this host" }, async () => {
  server.setScenario("remote-operator");
  const page = await browser.newPage(VIEWPORTS.desktop);
  try {
    await page.beforeLoad(`try { if (!sessionStorage.getItem("__e2e_init")) { localStorage.clear(); sessionStorage.setItem("__e2e_init", "1"); } localStorage.setItem("spawn.locale", "zh"); } catch {}`);
    await page.send("HeapProfiler.enable");
    await page.send("Performance.enable");
    await page.goto(`${server.origin}/#/fleet`);
    await page.waitFor(() => document.querySelector("main") !== null, { what: "the dashboard shell" });
    await page.waitForText("待你处理");

    for (let i = 0; i < SOAK_WARMUP_ROUNDS; i += 1) await round(page);
    const baseline = await sample(page);
    const idle = await sample(page);
    for (let i = 0; i < SOAK_ROUNDS; i += 1) await round(page);
    const final = await sample(page);

    console.log(soakSummary(baseline, final, SOAK_ROUNDS));
    console.log(
      `  A/A idle  heap ${idle.heapUsed - baseline.heapUsed} B, nodes ${idle.nodes - baseline.nodes}, listeners ${idle.listeners - baseline.listeners}, elements ${idle.elements - baseline.elements}`,
    );
    for (const value of [...Object.values(baseline), ...Object.values(final)]) assert.ok(Number.isFinite(value), "every metric was sampled");
    assert.deepEqual(soakBreaches(baseline, final), [], "the soak stays within SOAK_BUDGET");
    assert.deepEqual(page.errors, [], "the page raised no errors");
    assert.deepEqual([...new Set(server.unhandled)], [], "the soak reads no fixture answers");
  } finally {
    await page.close();
  }
});
