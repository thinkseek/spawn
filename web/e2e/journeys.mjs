// The browser journeys of docs/ui-blueprint.md (J-UI-01 .. J-UI-08), each in
// a desktop (1440×900) and a mobile (390×844) tab of a real headless
// Chrome/Chromium (cdp.mjs), against the built UI served by the fixture
// server (fixture-server.mjs). Run by scripts/web-e2e.sh:
//
//   node --test --test-concurrency=1 web/e2e/journeys.mjs
//
// Not named `*.test.mjs` and not under web/test/: `node --test` in web/ (the
// gate's check-web) never discovers it, so a host without a browser runs
// the pure tests only. `SPAWN_WEB_E2E_SCREENSHOTS=<dir>` saves a PNG of
// every journey's last screen.

import assert from "node:assert/strict";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";

import { VIEWPORTS, findChrome, launchBrowser } from "./cdp.mjs";
import {
  DEEP_CHILD_TITLE,
  OBSERVE_ADDRESS,
  OBSERVE_EXT_ADDRESS,
  OBSERVE_UNDERLAY_MARKER,
  READONLY_ERROR,
  SUPERVISOR,
  WORKER,
} from "./fixtures.mjs";
import { startFixtureServer } from "./fixture-server.mjs";
import { aboveFold, alignedRow, inside, noHorizontalOverflow, noneOverlap, unobstructed } from "./geometry.mjs";
import { clusterWords, normalizeHome, reasonWords, supervisorBadge } from "../src/homeModel.ts";

const SHOTS = process.env.SPAWN_WEB_E2E_SCREENSHOTS?.trim() || null;
if (SHOTS) mkdirSync(SHOTS, { recursive: true });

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
  await browser?.close();
  await server?.close();
});

/** A fresh tab on `hash` in `scenario`, the UI in `locale`; `run(page)`
 * drives it (`prepare(state)` sets the server up before the first load). After it: no uncaught error, no console error, no read the
 * fixtures do not answer, and a screenshot when asked for. */
async function journey(name, viewport, scenario, hash, run, { locale = "zh", prepare = null } = {}) {
  server.setScenario(scenario);
  prepare?.(server.state);
  const page = await browser.newPage(viewport);
  try {
    await page.beforeLoad(`try { localStorage.setItem("spawn.locale", ${JSON.stringify(locale)}); } catch {}`);
    await page.goto(`${server.origin}/${hash}`);
    await page.waitFor(() => document.querySelector("main, [role=dialog]") !== null, { what: "the dashboard shell" });
    await run(page);
    assert.deepEqual(page.errors, [], `${name}: the page raised errors`);
    assert.deepEqual([...new Set(server.unhandled)], [], `${name}: reads no fixture answers`);
  } finally {
    if (SHOTS) await page.screenshot(join(SHOTS, `${name}-${viewport.name}.png`)).catch(() => undefined);
    await page.close();
  }
}

async function overflow(page) {
  return page.evaluate(() => ({ scrollWidth: document.documentElement.scrollWidth, innerWidth: window.innerWidth }));
}

async function assertNoOverflow(page, where) {
  const metrics = await overflow(page);
  assert.ok(noHorizontalOverflow(metrics), `${where}: page scrolls sideways (${metrics.scrollWidth} > ${metrics.innerWidth})`);
}

async function bodyText(page) {
  return page.evaluate(() => document.body.innerText);
}

/** Poll a Node-side predicate against the live fixture attach recorder. */
async function waitForAttach(predicate, what, timeoutMs = 12_000, intervalMs = 100) {
  const deadline = Date.now() + timeoutMs;
  let last;
  for (;;) {
    last = predicate();
    if (last) return last;
    if (Date.now() > deadline) {
      throw new Error(`J-UI-09: timed out waiting for ${what}; last=${JSON.stringify(last)}`);
    }
    await sleep(intervalMs);
  }
}

/** Page-side sampler for the @xterm viewport. @xterm/xterm 6's default
 * renderer is the DOM renderer (`xterm-dom-renderer-owner-*`): glyphs are
 * `<span class="xterm-fg-N">` runs whose computed colors are the normalized
 * dark-terminal palette, and the opaque dark surface is the observe layer's
 * `background: var(--terminal)` (the xterm layers themselves are
 * transparent). Self-contained so CDP can serialize it. */
function sampleObserveDomTheme() {
  // This Chromium serializes used colors as `rgb(...)` for xterm's inline
  // hex spans but leaves the CSS-token surface as the authored
  // `oklch(...)` string, so both syntaxes must parse. The OKLCH math mirrors
  // web/src/components/agents/xtermTheme.ts (the deterministic fallback).
  const oklchToRgb = (lightness, chroma, hueDegrees) => {
    const hue = (hueDegrees * Math.PI) / 180;
    const a = chroma * Math.cos(hue);
    const b = chroma * Math.sin(hue);
    const lPrime = lightness + 0.3963377774 * a + 0.2158037573 * b;
    const mPrime = lightness - 0.1055613458 * a - 0.0638541728 * b;
    const sPrime = lightness - 0.0894841775 * a - 1.291485548 * b;
    const l = lPrime ** 3;
    const m = mPrime ** 3;
    const s = sPrime ** 3;
    const linear = [
      4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s,
      -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s,
      -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s,
    ];
    const encode = (value) => {
      const channel = Math.min(1, Math.max(0, value));
      const encoded = channel <= 0.0031308 ? 12.92 * channel : 1.055 * channel ** (1 / 2.4) - 0.055;
      return Math.round(encoded * 255);
    };
    return { r: encode(linear[0]), g: encode(linear[1]), b: encode(linear[2]) };
  };
  const parseRgb = (value) => {
    if (!value) return null;
    const rgbMatch = value.match(
      /rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+)\s*)?\)/i,
    );
    if (rgbMatch) {
      return {
        r: Math.round(Number(rgbMatch[1])),
        g: Math.round(Number(rgbMatch[2])),
        b: Math.round(Number(rgbMatch[3])),
        a: rgbMatch[4] === undefined ? 1 : Number(rgbMatch[4]),
        css: value,
      };
    }
    const oklchMatch = value.match(
      /oklch\(\s*([\d.]+)(%?)\s+([\d.]+)\s+([\d.]+)(?:\s*\/\s*([\d.]+)(%?))?\s*\)/i,
    );
    if (oklchMatch) {
      const lightness = Number(oklchMatch[1]) * (oklchMatch[2] === "%" ? 0.01 : 1);
      const chroma = Number(oklchMatch[3]);
      const hue = Number(oklchMatch[4]);
      const alpha =
        oklchMatch[5] === undefined ? 1 : Number(oklchMatch[5]) * (oklchMatch[6] === "%" ? 0.01 : 1);
      return { ...oklchToRgb(lightness, chroma, hue), a: alpha, css: value };
    }
    return null;
  };
  const luminance = (color) =>
    color ? 0.2126 * color.r + 0.7152 * color.g + 0.0722 * color.b : null;
  const host = document.querySelector(".agent-observe-host");
  if (!host) return { found: false };
  const xterm = host.querySelector(".xterm");
  const layer = document.querySelector(".agent-observe-layer");
  const section = document.querySelector("section[data-theme='dark']");
  const spans = [...host.querySelectorAll(".xterm-rows span")]
    .map((span) => ({
      text: (span.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 48),
      cls: span.className,
      color: getComputedStyle(span).color,
      rgb: parseRgb(getComputedStyle(span).color),
    }))
    .filter((span) => span.text.length > 0);
  const classIs = (cls, slot) => new RegExp(`(?:^|\\s)xterm-fg-${slot}(?:\\s|$)`).test(cls);
  const pick = (list) => {
    for (const span of list) {
      if (span.rgb && span.rgb.a > 0.5) return { css: span.color, rgb: span.rgb, text: span.text, cls: span.cls };
    }
    return null;
  };
  // The scripted marker paints SGR 32 (green) and SGR 36 (cyan); xterm maps
  // them to the theme's normalized `green`/`cyan` slots.
  const green = pick(spans.filter((span) => classIs(span.cls, 2)));
  const cyan = pick(spans.filter((span) => classIs(span.cls, 6)));
  // Default-foreground CJK runs carry no xterm-fg-N class.
  const defaultFg = pick(
    spans.filter((span) => !/xterm-fg-\d+/.test(span.cls) && /[一-鿿]/.test(span.text)),
  );
  const colored = spans.filter(
    (span) =>
      span.rgb &&
      span.rgb.a > 0.5 &&
      Math.max(span.rgb.r, span.rgb.g, span.rgb.b) - Math.min(span.rgb.r, span.rgb.g, span.rgb.b) > 24,
  );
  const layerBg = parseRgb(layer ? getComputedStyle(layer).backgroundColor : null);
  const sectionBg = parseRgb(section ? getComputedStyle(section).backgroundColor : null);
  return {
    found: Boolean(xterm && spans.length > 0),
    renderer: xterm?.className ?? null,
    canvasCount: host.querySelectorAll("canvas").length,
    spanCount: spans.length,
    layerBg,
    sectionBg,
    layerLum: luminance(layerBg),
    sectionLum: luminance(sectionBg),
    green,
    cyan,
    defaultFg,
    coloredCount: colored.length,
    coloredClasses: [...new Set(colored.map((span) => span.cls))].slice(0, 8),
  };
}

/** Assert the sampled DOM theme is the dark terminal island with the
 * normalized ANSI palette: opaque near-black surface, pastel green/cyan
 * glyphs and light default foreground. */
function assertObserveDarkPalette(sample, where) {
  assert.ok(sample.found, `the xterm DOM surface was sampled (${where}): ${JSON.stringify(sample)}`);
  assert.ok(
    /xterm-dom-renderer-owner/.test(sample.renderer ?? ""),
    `xterm 6 paints with the DOM renderer (${where}): ${sample.renderer}`,
  );
  assert.equal(sample.canvasCount, 0, `the DOM renderer owns the surface, no canvases (${where})`);
  assert.ok(sample.layerBg && sample.layerBg.a > 0.9, `the observe layer has an opaque background (${where}): ${JSON.stringify(sample.layerBg)}`);
  assert.ok(
    sample.layerLum !== null && sample.layerLum < 60,
    `the terminal surface stays near-black (${where}, layerLum=${sample.layerLum})`,
  );
  assert.ok(sample.green, `a green xterm-fg-2 marker run is painted (${where}): ${JSON.stringify(sample.green)}`);
  assert.ok(
    sample.green.rgb.g > 150 && sample.green.rgb.g - sample.green.rgb.r > 15 && sample.green.rgb.g - sample.green.rgb.b > 5,
    `the green SGR marker is the normalized pastel green (${where}): ${JSON.stringify(sample.green.rgb)}`,
  );
  assert.ok(sample.cyan, `a cyan xterm-fg-6 marker run is painted (${where}): ${JSON.stringify(sample.cyan)}`);
  assert.ok(
    sample.cyan.rgb.g > 150 && sample.cyan.rgb.b > 150 && Math.min(sample.cyan.rgb.g, sample.cyan.rgb.b) - sample.cyan.rgb.r > 20,
    `the cyan SGR marker is the normalized pastel cyan (${where}): ${JSON.stringify(sample.cyan.rgb)}`,
  );
  assert.ok(
    sample.defaultFg && sample.defaultFg.rgb.r > 170 && sample.defaultFg.rgb.g > 170 && sample.defaultFg.rgb.b > 170,
    `the default CJK foreground is light on the dark surface (${where}): ${JSON.stringify(sample.defaultFg?.rgb)}`,
  );
  assert.ok(sample.coloredCount >= 2, `both ANSI color runs are present (${where}, coloredCount=${sample.coloredCount})`);
}

/** Flip the app theme through the same localStorage + custom event the
 * ThemeSwitch listens to; returns the applied <html data-theme>. */
async function applyObserveTheme(theme) {
  try {
    window.localStorage.setItem("spawn.theme", theme);
  } catch {
    // Storage unavailable in some hardened contexts; the waitFor below fails
    // with a clear timeout instead.
  }
  window.dispatchEvent(new Event("spawn:theme-change"));
  await new Promise((resolve) => setTimeout(resolve, 150));
  return document.documentElement.dataset.theme ?? null;
}

/** Return the theme choice to the default (`system`) so later journeys in
 * the shared browser profile start from the host preference. */
async function resetObserveTheme(page) {
  return page.evaluate(applyObserveTheme, "system");
}

/** J-UI-09 happy path: the real @xterm viewport over the RFC6455 fixture
 * stream — ready/size grids, CJK+ANSI paint, ack-only frames, a journey
 * driven 1012 drain with a second ticket, Snapshot/Live toggling with
 * unmount/1000 close and a third ticket, the xterm 6 DOM-renderer dark
 * surface with the normalized ANSI palette in both page themes, and the
 * bilingual segmented toggle/badge. */
async function runJUi09ObserveHappy(page) {
  // 1. Boot: dynamic xterm chunk -> Terminal open -> ticket #1 -> WS ->
  //    ready (72x18) -> scripted CJK/ANSI marker -> size (96x24).
  await page.waitFor(
    () => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-cols") === "72",
    { timeout: 20_000, what: "xterm ready grid 72 cols (ready frame)" },
  );
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 10_000, what: "first CJK marker in the xterm buffer" },
    "CJK-中文-MARKER-452",
  );
  const firstBuffer = await page.evaluate(
    () => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "",
  );
  assert.ok(firstBuffer.includes("ANSI-MARKER-452"), `ANSI marker painted into the xterm buffer: ${firstBuffer}`);
  await page.waitFor(
    () => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-cols") === "96",
    { timeout: 10_000, what: "size frame resizes the grid to 96 cols" },
  );

  // 2. The browser sends ONLY coalesced {"type":"ack","bytes":n} frames,
  //    n a positive integer within the server's outstanding credit.
  await page.frames(2);
  await waitForAttach(() => server.attach.frames.length >= 1, "the first ack frame", 10_000);
  for (const frame of server.attach.frames) {
    assert.match(frame.text, /^\{"type":"ack","bytes":[1-9][0-9]*\}$/, `the only client text frame is an ack: ${frame.text}`);
  }
  assert.ok(server.attach.sessions[0]?.acks.length >= 1, "session 1 recorded at least one ack");
  assert.deepEqual(server.attach.violations, [], `the attach simulator saw no protocol violations: ${JSON.stringify(server.attach.violations)}`);
  assert.ok(
    server.attach.upgrades.every((upgrade) => upgrade.accepted && upgrade.protocol === "spawn-terminal.v1"),
    "every upgrade accepted with the exact spawn-terminal.v1 subprotocol",
  );

  // 3. Journey-driven 1012 drain of session 1: the controller classifies
  //    1012 as a transient drain and reconnects with a fresh ticket (#2),
  //    whose scripted marker carries the second-ticket assertion.
  const drainedId = server.attach.drainOldestSession();
  assert.equal(drainedId, 1, "drained the oldest open session (id 1)");
  await waitForAttach(() => server.attach.tickets.length >= 2, "the reconnect ticket", 15_000);
  assert.equal(server.attach.tickets[0].address, OBSERVE_ADDRESS);
  assert.equal(server.attach.tickets[1].address, OBSERVE_ADDRESS);
  assert.notEqual(
    server.attach.tickets[0].ticket,
    server.attach.tickets[1].ticket,
    "the reconnect mints a fresh one-shot ticket",
  );
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "second-ticket reconnect marker in the xterm buffer" },
    "RECONNECT-SECOND-TICKET-OK",
  );
  await waitForAttach(() => (server.attach.sessions[1]?.acks.length ?? 0) >= 1, "session 2 recorded an ack", 10_000);
  for (const session of server.attach.sessions) {
    for (const ack of session.acks) {
      assert.ok(Number.isInteger(ack.bytes) && ack.bytes >= 1, `every ack byte count is a positive integer: ${JSON.stringify(ack)}`);
    }
  }
  assert.deepEqual(server.attach.violations, [], `no protocol violations after the drain reconnect: ${JSON.stringify(server.attach.violations)}`);
  assert.equal(
    server.attach.upgrades.filter((upgrade) => upgrade.accepted).length,
    2,
    "two accepted upgrades correspond to the two tickets",
  );

  // 4. Switch to Snapshot: the observe layer unmounts (the viewport cleanup
  //    closes the socket with 1000) and the polled snapshot underlay is the
  //    visible surface carrying the fixture marker.
  await page.click('[data-observe-mode="snapshot"]');
  await page.waitForText(OBSERVE_UNDERLAY_MARKER, { timeout: 8_000 });
  await page.waitFor(
    () => document.querySelector(".agent-observe-layer") === null,
    { timeout: 8_000, what: "the observe layer unmounted in Snapshot mode" },
  );
  await waitForAttach(
    () => server.attach.sessions.some((session) => session.clientCloseCode === 1000),
    "a client-initiated 1000 close when switching to Snapshot",
    10_000,
  );
  await assertNoOverflow(page, "J-UI-09 snapshot mode");

  // 5. Back to Live: a fresh viewport mounts, mints ticket #3, opens session
  //    3 and paints the marker again. The DOM renderer must show the opaque
  //    dark terminal surface with the normalized green/cyan ANSI runs.
  await page.click('[data-observe-mode="live"]');
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 20_000, what: "the remounted xterm reached its ready frame" },
  );
  await waitForAttach(() => server.attach.tickets.length >= 3, "the post-toggle Live ticket", 15_000);
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "marker repainted in the remounted xterm buffer" },
    "CJK-中文-MARKER-452",
  );
  await page.frames(8);
  await sleep(450);
  const darkSample = await page.evaluate(sampleObserveDomTheme);
  assertObserveDarkPalette(darkSample, "initial page theme");

  // 6. Toggle the page theme to light and back: the terminal island is a
  //    hardcoded `section[data-theme="dark"]` whose --terminal tokens and
  //    the xterm theme resolved at mount are theme-independent, so the DOM
  //    surface and every palette color stay byte-identical.
  const lightApplied = await page.evaluate(applyObserveTheme, "light");
  assert.equal(lightApplied, "light", "the theme event applied the light dataset");
  await page.waitFor(
    () => document.documentElement.dataset.theme === "light",
    { timeout: 5_000, what: "<html data-theme=light>" },
  );
  await sleep(400);
  const lightSample = await page.evaluate(sampleObserveDomTheme);
  assertObserveDarkPalette(lightSample, "light page theme");
  assert.equal(
    lightSample.layerBg.css,
    darkSample.layerBg.css,
    "the terminal surface background is unchanged by the page theme",
  );
  for (const slot of ["green", "cyan", "defaultFg"]) {
    assert.equal(
      lightSample[slot]?.css ?? null,
      darkSample[slot]?.css ?? null,
      `the xterm ${slot} color is baked at mount and survives the page theme toggle`,
    );
  }
  await page.evaluate(applyObserveTheme, "dark");
  await page.waitFor(
    () => document.documentElement.dataset.theme === "dark",
    { timeout: 5_000, what: "<html data-theme=dark restored>" },
  );
  await sleep(200);
  const restoredSample = await page.evaluate(sampleObserveDomTheme);
  assertObserveDarkPalette(restoredSample, "dark page theme restored");
  assert.equal(restoredSample.green.css, darkSample.green.css, "the green palette survives the round trip");
  assert.equal(restoredSample.cyan.css, darkSample.cyan.css, "the cyan palette survives the round trip");

  // 7. The bilingual segmented toggle and the status badge reflect Live.
  const modes = await page.evaluate(() =>
    [...document.querySelectorAll("[data-observe-mode]")].map((button) => ({
      mode: button.getAttribute("data-observe-mode"),
      pressed: button.getAttribute("aria-pressed"),
      text: button.textContent?.trim() ?? "",
    })),
  );
  assert.deepEqual(modes.map((mode) => mode.mode), ["live", "snapshot"], "the segmented pair is Live then Snapshot");
  const liveMode = modes.find((mode) => mode.mode === "live");
  const snapshotMode = modes.find((mode) => mode.mode === "snapshot");
  assert.equal(liveMode.pressed, "true", "Live is aria-pressed after returning to Live");
  assert.equal(snapshotMode.pressed, "false", "Snapshot is not pressed");
  assert.ok(liveMode.text.includes("实时"), `the Live label is bilingual zh 实时: ${liveMode.text}`);
  assert.ok(snapshotMode.text.includes("快照"), `the Snapshot label is bilingual zh 快照: ${snapshotMode.text}`);
  const badgeText = await page.evaluate(
    () => document.querySelector(".agent-observe-badge")?.textContent?.trim() ?? "",
  );
  assert.ok(badgeText.includes("实时"), `the status badge reads 实时: ${badgeText}`);

  await assertNoOverflow(page, "J-UI-09 live observe");

  // Leave the shared browser profile's theme choice at the default so later
  // journeys (notably the mobile J-UI-09 in the same process) start clean.
  await resetObserveTheme(page);
}

/** J-UI-09b: an external terminal whose attach ticket is refused with 403
 * lands on the non-retryable fallback (both Retry buttons disabled), never
 * opens a WS or retries, and keeps the snapshot underlay visible. */
async function runJUi09ObserveForbidden(page) {
  await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
  await page.waitFor(
    () => {
      const layer = document.querySelector("[data-observe-layer]");
      return (
        layer?.getAttribute("data-observe-layer") === "fallback" &&
        layer?.getAttribute("data-attach-reason") === "ticket_forbidden"
      );
    },
    { timeout: 10_000, what: "the fallback layer is tagged ticket_forbidden" },
  );
  const text = await bodyText(page);
  assert.ok(
    text.includes("403"),
    `the forbidden fallback title names the 403 status: ${text.replace(/\s+/g, " ").slice(0, 300)}`,
  );
  const retryDisabled = await page.evaluate(() => ({
    toolbar: document.querySelector("[data-attach-retry]")?.disabled ?? null,
    fallback: document.querySelector("[data-attach-fallback-retry]")?.disabled ?? null,
  }));
  assert.equal(retryDisabled.toolbar, true, "the toolbar Retry is disabled for a non-retryable 403");
  assert.equal(retryDisabled.fallback, true, "the fallback Retry is disabled for a non-retryable 403");

  await waitForAttach(() => server.find(/attach-ticket$/, "POST").length >= 1, "the forbidden ticket POST", 10_000);
  assert.equal(
    server.find(/attach-ticket$/, "POST").length,
    1,
    "exactly one ticket POST: the 403 classification has no auto-reconnect",
  );
  assert.equal(server.attach.tickets.length, 0, "the 403 ticket route never mints a ticket");
  assert.equal(server.attach.upgrades.length, 0, "no WebSocket upgrade is attempted after a 403 ticket");
  assert.deepEqual(server.attach.violations, [], "the attach simulator recorded no protocol violations");

  await page.waitForText(OBSERVE_UNDERLAY_MARKER, { timeout: 8_000 });
  await assertNoOverflow(page, "J-UI-09b 403 fallback");
}

/** The open drawer (`aside[role=dialog]`) and its header controls. */
async function drawerHeader(page) {
  return page.evaluate(() => {
    const dialog = [...document.querySelectorAll("aside[role=dialog]")].at(-1);
    if (!dialog) return null;
    const header = dialog.querySelector("header");
    const box = (el) => (el ? el.getBoundingClientRect().toJSON() : null);
    const shown = (el) => el && getComputedStyle(el).display !== "none" && el.getBoundingClientRect().width > 0;
    const close = header.querySelector("button[aria-label=Close]");
    const kbd = header.querySelector("kbd");
    // Every labelled button of the header (the timeline button), wherever
    // it sits: the row is a geometric claim, not a DOM one.
    const extra = [...header.querySelectorAll("button")].filter((el) => el !== close && shown(el) && el.innerText.trim() !== "");
    return {
      dialog: box(dialog),
      title: header.querySelector("h2")?.innerText ?? null,
      close: box(close),
      kbd: shown(kbd) ? box(kbd) : null,
      actions: extra.map((el) => ({ text: el.innerText.trim(), box: box(el) })),
    };
  });
}

/** Home against `GET /api/home` as the page reads it: the tone, each
 * reason, the nodes, the supervisor, always-on, the agents, the cards to act
 * on and the badge say the answer's own figures, none recounted. Returns the
 * answer. */
async function assertHomeIsTheAnswer(page, where) {
  await page.waitForElement('[data-testid="supervisor-card"]');
  const home = normalizeHome(await page.evaluate(async () => (await fetch("/api/home")).json()));
  const seen = await page.evaluate(() => {
    const text = (selector) => document.querySelector(selector)?.innerText ?? null;
    return {
      tone: text('[data-testid="system-tone"]'),
      reasons: [...document.querySelectorAll('[data-testid="system-reasons"] li')].map((li) => li.innerText.trim()),
      nodes: text('[data-testid="tile-nodes"]'),
      alwaysOn: text('[data-testid="tile-always-on"]'),
      agents: text('[data-testid="tile-agents"]'),
      supervisor: document.querySelector('[data-testid="supervisor-card"]')?.getAttribute("data-state") ?? null,
      supervisorText: text('[data-testid="supervisor-card"]'),
      badges: [...document.querySelectorAll('[data-testid="home-act-count"]')].map((el) => el.innerText.trim()),
      actionKeys: [...document.querySelectorAll("[data-action-key]")].map((el) => el.getAttribute("data-action-key")),
      body: document.body.innerText,
    };
  });
  const tone = { healthy: "运行正常", attention: "需要关注", degraded: "系统降级" }[home.system_status.tone];
  assert.ok(seen.tone?.includes(tone), `${where}: the tone reads ${seen.tone}, the answer says ${tone}`);
  assert.deepEqual(
    seen.reasons,
    home.system_status.reasons.map((reason) => reasonWords(reason, "zh").text),
    `${where}: the reasons are not the answer's`,
  );
  const nodes = clusterWords(home.cluster.topology, "zh");
  assert.ok(seen.nodes?.includes(nodes.figure) && seen.nodes.includes(nodes.line), `${where}: the nodes tile reads ${seen.nodes}`);
  if (home.cluster.topology.kind === "cluster") {
    assert.ok(!seen.body.includes("单机控制面"), `${where}: "单机控制面" shows with workers enrolled`);
  }
  assert.equal(seen.supervisor, home.supervisor.state.kind, `${where}: the supervisor card's state`);
  assert.ok(seen.supervisorText?.includes(supervisorBadge(home.supervisor.state, "zh").label), `${where}: the supervisor badge`);
  assert.ok(seen.alwaysOn?.includes(`${home.always_on.running}/${home.always_on.expected}`), `${where}: always-on reads ${seen.alwaysOn}`);
  assert.ok(seen.agents?.includes(String(home.agents.running)), `${where}: the agents tile reads ${seen.agents}`);
  assert.deepEqual(
    seen.actionKeys,
    home.action_required.items.filter((item) => item.tone === "act").map((item) => item.key),
    `${where}: the cards to act on are not the answer's, in its order`,
  );
  for (const badge of seen.badges) assert.equal(badge, String(home.action_required.act_count), `${where}: the badge`);
  assert.ok(!/undefined|NaN|\[object Object\]/.test(seen.body), `${where}: a broken value shows`);
  return home;
}

function assertHeaderRow(header, where) {
  assert.ok(header, `${where}: no drawer open`);
  const controls = [...header.actions.map((action) => action.box), ...(header.kbd ? [header.kbd] : []), header.close];
  assert.ok(alignedRow(controls, 3), `${where}: header controls are not on one line: ${JSON.stringify(controls.map((b) => b.y + b.height / 2))}`);
  assert.ok(noneOverlap(controls), `${where}: header controls overlap`);
  for (const control of controls) assert.ok(inside(control, header.dialog), `${where}: a header control leaves the drawer`);
}

for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.mobile]) {
  const mobile = viewport.mobile;
  describe(`${viewport.name} ${viewport.width}×${viewport.height}`, { skip: chrome ? false : "no Chrome or Chromium on this host" }, () => {
    test("J-UI-01 Action Required: readable ask, reply in place, honest read-only, Open keeps the reply above the fold", async () => {
      // remote-operator: the supervisor's raw reason code is put in words, and
      // a reply typed on Home goes once, with its key, and is confirmed.
      await journey("J-UI-01-remote-operator", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        const home = await assertHomeIsTheAnswer(page, "Home");
        assert.equal(home.cluster.topology.kind, "cluster", "n252 and n199 are enrolled");
        assert.equal(home.supervisor.state.kind, "needs_human", "the supervisor waits on its owner");
        const reply = 'form[data-quick-reply="true"] input';
        await page.waitFor(
          (selector) => {
            const input = document.querySelector(selector);
            return input !== null && !input.disabled;
          },
          { what: "the reply box, once the probe says it may type" },
          reply,
        );
        const text = await bodyText(page);
        assert.ok(text.includes("等待你回复"), "the ask is not put in words");
        assert.ok(!text.includes("WAITING_FOR_USER_INPUT"), "the raw reason code shows");
        assert.ok(!text.includes("请打开 Agent 回复"), "a dead-end 'open the agent to reply' shows");
        const probes = server.find(new RegExp(`^/api/approvals/${SUPERVISOR}/act$`), "POST");
        assert.ok(probes.length >= 1 && probes.every((entry) => entry.body?.probe === true), "no probe before the box enabled");

        // Open: the agent's drawer, its reply box focused and above the fold.
        await page.click({ text: "打开 Agent", selector: "button" });
        await page.waitForElement('aside[role=dialog] [data-agent-reply="true"] textarea');
        await page.waitFor(() => location.hash === "#/fleet/session_supervisor", { what: "the agent's route" });
        await page.waitFor(() => document.activeElement?.tagName === "TEXTAREA", { what: "the reply box takes the focus" });
        await page.frames(3);
        const box = await page.rect('aside[role=dialog] [data-agent-reply="true"] textarea');
        assert.ok(aboveFold(box, viewport), `the reply box is below the fold: ${JSON.stringify(box)}`);
        assert.ok((await bodyText(page)).includes("需要你处理"), "the drawer does not say what it waits on");
        await page.press("Escape");
        await page.waitFor(() => document.querySelector("aside[role=dialog]") === null, { what: "the drawer closes" });

        // Reply in place: Enter twice sends one command, one key.
        server.clear();
        await page.click(reply);
        await page.type("Open the PR now; the deploy can follow.");
        await page.press("Enter");
        await page.press("Enter");
        await page.waitForText("已发送，等待 Agent 读到");
        assert.ok(await page.exists('[data-action-sent="true"]'), "the answered item left no line on the card");
        const writes = server.find(new RegExp(`^/api/approvals/${SUPERVISOR}/act$`), "POST").filter((entry) => entry.body?.probe !== true);
        assert.equal(writes.length, 1, "the reply was sent more than once");
        const [write] = writes;
        assert.equal(write.body.action, "text");
        assert.equal(write.body.text, "Open the PR now; the deploy can follow.");
        assert.match(write.body.key, /\S{8,}/);
        assert.equal(write.headers["idempotency-key"], write.body.key, "the Idempotency-Key header is not the body's key");
        await assertNoOverflow(page, "Home");
      });

      // remote-readonly: no box; the server's reason, in words, no dead end.
      await journey(
        "J-UI-01-remote-readonly",
        viewport,
        "remote-readonly",
        "#/fleet",
        async (page) => {
        await page.waitForText(`这里不能回复它：${READONLY_ERROR}`);
        // n199 has been silent for an hour: the server says degraded, and why.
        const home = await assertHomeIsTheAnswer(page, "Home (read-only, n199 lost)");
        assert.equal(home.system_status.tone, "degraded");
        assert.ok(
          home.system_status.reasons.some((reason) => reason.kind === "node_offline" && reason.nodes.includes("n199")),
          "n199's loss is a reason",
        );
        assert.equal(await page.exists('form[data-quick-reply="true"]'), false, "a reply box shows to a viewer");
        const text = await bodyText(page);
        assert.ok(!text.includes("请打开 Agent 回复"), "a viewer is told to open the agent to reply");
        assert.ok(!text.includes("WAITING_FOR_USER_INPUT"), "the raw reason code shows");
        const writes = server.find(/^\/api\/(approvals|sessions)\//, "POST").filter((entry) => entry.body?.probe !== true);
        assert.deepEqual(writes, [], "a viewer's page wrote");
        await assertNoOverflow(page, "Home (read-only)");
        },
        {
          prepare: (state) => {
            state.n199Lost = true;
          },
        },
      );

      // local-operator: a prompt's own answers, pressed once, confirmed.
      await journey("J-UI-01-local-operator", viewport, "local-operator", "#/fleet", async (page) => {
        await page.waitForText("Allow once");
        await assertHomeIsTheAnswer(page, "Home (local)");
        await page.waitFor(
          () => [...document.querySelectorAll("button")].some((b) => b.innerText.trim() === "Allow once" && !b.disabled),
          { what: "Allow once enabled by the probe" },
        );
        assert.ok(await page.exists({ text: "Deny", selector: "button" }), "no Deny");
        server.clear();
        await page.click({ text: "Allow once", selector: "button" });
        await page.waitForText("已发送：Allow once");
        const writes = server.find(/\/act$/, "POST").filter((entry) => entry.body?.probe !== true);
        assert.equal(writes.length, 1);
        assert.equal(writes[0].body.action, "allow");
        assert.equal(writes[0].body.choice_id, "allow");
        assert.match(writes[0].body.approval_id, /^session_worker_local:/);
        assert.equal(writes[0].headers["idempotency-key"], writes[0].body.key);
        await assertNoOverflow(page, "Home (local)");
      });
    });

    test("J-UI-02 Agent drawer: one header row, a remote screen without an error box or a 3 s pane poll", async () => {
      await journey("J-UI-02-supervisor", viewport, "remote-operator", `#/fleet/${SUPERVISOR}`, async (page) => {
        await page.waitForElement("aside[role=dialog] header button[aria-label=Close]");
        await page.waitForText(mobile ? "时间线" : "会话时间线");
        await page.frames(3);
        const header = await drawerHeader(page);
        assert.equal(header.actions.length, 1, "the header has no timeline button");
        assert.equal(header.actions[0].text.replace(/\s+/g, ""), mobile ? "时间线" : "会话时间线");
        assertHeaderRow(header, "agent drawer");
        if (!mobile) assert.ok(header.kbd, "no esc hint on a desktop");
        // The pane is on another host; the screen the judgement kept shows.
        await page.waitForText("判断时截取");
        const text = await bodyText(page);
        assert.ok(!text.includes("这次没能读到它的屏幕"), "a remote pane reads as an error");
        assert.ok(text.includes("HUMAN: Open the PR against main now"), "the kept screen does not show");
        await assertNoOverflow(page, "agent drawer");
      });

      await journey("J-UI-02-worker", viewport, "remote-operator", `#/fleet/${WORKER}`, async (page) => {
        const note = "它在另一台主机上运行，这里读不到它的屏幕";
        await page.waitForText(note);
        const opened = Date.now();
        const panel = await page.evaluate((want) => {
          const el = [...document.querySelectorAll("aside[role=dialog] section")].find((section) => section.innerText.includes(want));
          return el ? el.getBoundingClientRect().toJSON() : null;
        }, note);
        assert.ok(panel && panel.height <= 160, `the remote screen note is a tall box: ${panel?.height}px`);
        assertHeaderRow(await drawerHeader(page), "worker drawer");
        await sleep(7_000);
        const panes = server.find(new RegExp(`^/api/sessions/${WORKER}/pane$`)).filter((entry) => entry.at >= opened - 2_000);
        assert.ok(panes.length <= 2, `the pane of a remote agent is read every few seconds (${panes.length} reads in 7 s)`);
        await assertNoOverflow(page, "worker drawer");
      });
    });

    test("J-UI-03 Feature mind map: a deep child keeps the canvas, the scroll and its place; links only on focus", async () => {
      await journey("J-UI-03", viewport, "remote-operator", "#/features", async (page) => {
        await page.click({ text: "导图", selector: "button" });
        await page.waitForElement('[data-mindmap-node="true"]');
        await page.frames(4);
        await sleep(300);
        const arcs = () => page.evaluate(() => document.querySelectorAll("[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g").length);
        assert.equal(await arcs(), 0, "cross-cutting links draw before anything is in focus");
        const node = (title) =>
          page.evaluate((want) => {
            const el = [...document.querySelectorAll('[data-mindmap-node="true"]')].find((card) => card.innerText.includes(want));
            return el ? el.getBoundingClientRect().toJSON() : null;
          }, title);
        if (!mobile) {
          // Hover lights a card's links; leaving clears them.
          await page.hover({ text: "机群看板与 Agent 详情", selector: '[data-mindmap-node="true"]', exact: false });
          await page.waitFor(() => document.querySelectorAll("[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g").length > 0, { what: "hover links" });
          await page.mouseTo(viewport.width - 4, viewport.height - 4);
          await page.waitFor(() => document.querySelectorAll("[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g").length === 0, { what: "links clear" });
        }
        // Every link on request, and off again.
        await page.click('[data-mindmap-all-links="true"]');
        await page.waitFor(() => document.querySelectorAll("[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g").length >= 8, { what: "all links" });
        await page.click('[data-mindmap-all-links="true"]');
        await page.waitFor(() => document.querySelectorAll("[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g").length === 0, { what: "links hidden again" });

        const canvas = await page.rect('[data-mindmap-canvas="true"]');
        let child = await node(DEEP_CHILD_TITLE);
        assert.ok(child, "the deep child is not on the map");
        if (!inside(child, canvas, -8)) {
          // Off the canvas's right edge (a phone): pan it in, as a finger does.
          const from = { x: canvas.x + canvas.width * 0.8, y: canvas.y + 40 };
          const dx = child.x + child.width - (canvas.x + canvas.width) + 48;
          await page.drag(from, { x: from.x - dx, y: from.y });
          await page.frames(3);
          child = await node(DEEP_CHILD_TITLE);
          assert.ok(inside(child, canvas, -8), "panning did not bring the deep child in");
        }
        const scrollBefore = await page.evaluate(() => ({ window: window.scrollY, shell: document.querySelector("[data-mindmap-shell=true]")?.scrollTop ?? 0 }));
        await page.evaluate((want) => {
          const card = [...document.querySelectorAll('[data-mindmap-node="true"]')].find((el) => el.innerText.includes(want));
          card.querySelector("button").setAttribute("data-e2e-target", "deep-child");
        }, DEEP_CHILD_TITLE);
        await page.click('[data-e2e-target="deep-child"]');
        await page.waitForElement('[data-mindmap-overlay-drawer="true"]');
        await page.frames(4);
        await sleep(400);
        const canvasAfter = await page.rect('[data-mindmap-canvas="true"]');
        const overlay = await page.rect('[data-mindmap-overlay-drawer="true"]');
        const childAfter = await node(DEEP_CHILD_TITLE);
        const scrollAfter = await page.evaluate(() => ({ window: window.scrollY, shell: document.querySelector("[data-mindmap-shell=true]")?.scrollTop ?? 0 }));
        assert.ok(Math.abs(canvasAfter.width - canvas.width) < 1, `the canvas shrank: ${canvas.width} → ${canvasAfter.width}`);
        assert.ok(Math.abs(canvasAfter.height - canvas.height) < 1, `the canvas changed height: ${canvas.height} → ${canvasAfter.height}`);
        assert.deepEqual(scrollAfter, scrollBefore, "the page scrolled on the click");
        const visible = unobstructed(canvasAfter, overlay);
        assert.ok(inside(childAfter, visible), `the inspector covers the clicked card: ${JSON.stringify({ childAfter, visible })}`);
        assert.ok((await arcs()) > 0, "the selected card's links do not draw");
        assert.ok(
          await page.evaluate((want) => document.querySelector('[data-mindmap-overlay-drawer="true"]').innerText.includes(want), DEEP_CHILD_TITLE),
          "the inspector names another capability",
        );
        await assertNoOverflow(page, "mind map");
      });
    });

    test("J-UI-04 Hardware: cached switches paint at once, n252's memory is real, n199 warming renders", async () => {
      await journey("J-UI-04", viewport, "remote-operator", "#/hardware", async (page) => {
        await page.waitForElement('[role=group] button[aria-pressed]');
        const card = (name) =>
          page.evaluate((want) => {
            const el = [...document.querySelectorAll("section button[aria-pressed]")].find((b) => b.querySelector("span")?.innerText === want);
            return el ? el.innerText : null;
          }, name);
        const n252 = await page.waitFor(
          () => [...document.querySelectorAll("section button[aria-pressed]")].find((b) => b.querySelector("span")?.innerText === "n252")?.innerText,
          { what: "n252's card" },
        );
        assert.match(n252, /211G \/ 512G · 可用 301G · 41\.2%/, "n252's memory is not its own reading");
        const n199 = await card("n199");
        assert.ok(n199 && !/NaN|undefined|Infinity/.test(n199), `n199's card: ${n199}`);
        assert.ok(!/NaN|Infinity/.test(await bodyText(page)), "a NaN shows");
        const scope = (label) => page.click({ text: label, selector: "[role=group] button" });
        const shownScope = () => page.evaluate(() => document.querySelector("[aria-busy] header span.ml-auto")?.innerText ?? "");
        const painted = async (want, what) => {
          await page.frames(2);
          const state = await page.evaluate(() => ({
            busy: document.querySelector("[aria-busy]")?.getAttribute("aria-busy"),
            loading: document.body.innerText.includes("正在加载…"),
          }));
          assert.equal(state.loading, false, `${what}: a loading block shows`);
          assert.equal(state.busy, "false", `${what}: the cached answer did not paint at once`);
          assert.ok((await shownScope()).includes(want), `${what}: the chart says ${await shownScope()}`);
        };
        // First pass: each scope read once (and its other windows warmed).
        for (const name of ["n252", "mac24", "n199", "全部节点"]) {
          await scope(name);
          await page.waitFor(() => document.querySelector("[aria-busy]")?.getAttribute("aria-busy") === "false", { what: `scope ${name}` });
          await sleep(700);
        }
        // Second pass: every switch is cached, so it paints in the click's frames.
        for (const name of ["n252", "mac24", "n199", "全部节点"]) {
          await scope(name);
          await painted(name === "全部节点" ? "全部节点" : name, `scope ${name}`);
          if (name === "n252") {
            const memory = await page.evaluate(() => document.querySelector("[aria-busy]")?.innerText ?? "");
            assert.match(memory, /内存占用\s*41\.2%/, "n252's memory KPI is not its reading");
          }
          if (name === "n199") assert.ok(!/NaN|Infinity/.test(await bodyText(page)), "n199's scope shows NaN");
        }
        for (const window of ["1h", "6h", "24h", "7d"]) {
          await page.click({ text: window, selector: "[role=radio] .ui-seg__text:not(.ui-seg__text-bold)" });
          await painted(`近 ${window}`, `window ${window}`);
        }
        await assertNoOverflow(page, "hardware");
      });
    });

    test("J-UI-05 Devices drawer paints on the click; every route and retired route renders clean", async () => {
      await journey("J-UI-05", viewport, "local-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        // A slow link: the drawer's shell still shows on the click.
        server.state.latencyMs = 900;
        if (mobile) {
          await page.click({ label: "打开侧边导航" });
          await page.waitForElement({ label: "侧边导航栏" });
        }
        await page.click({ text: "设备与访问", selector: "button" });
        await page.frames(2);
        const shell = await page.evaluate(() => {
          const dialog = [...document.querySelectorAll("aside[role=dialog]")].at(-1);
          return dialog ? dialog.querySelector("h2")?.innerText ?? "" : null;
        });
        assert.equal(shell, "设备与访问", "the drawer did not open on the click");
        server.state.latencyMs = 0;
        await page.waitForText("MacBook · Chrome", { timeout: 10_000 });
        await page.waitForText("iPhone · Safari");
        assertHeaderRow(await drawerHeader(page), "devices drawer");
        await assertNoOverflow(page, "devices drawer");
        await page.press("Escape");
        await page.waitFor(() => document.querySelector("aside[role=dialog]") === null, { what: "the drawer closes" });

        const routes = [
          ["#/fleet", "#/fleet"],
          ["#/missions", "#/missions"],
          ["#/agents", "#/agents"],
          ["#/features", "#/features"],
          ["#/cost", "#/cost"],
          ["#/hardware", "#/hardware"],
          ["#/scorecard", "#/scorecard"],
          ["#/grading", "#/grading"],
          ["#/sessions", "#/sessions"],
          ["#/rsi", "#/missions"],
          ["#/coverage", "#/features/coverage"],
          ["#/alerts", "#/fleet"],
          ["#/storage", "#/hardware"],
        ];
        for (const [hash, lands] of routes) {
          await page.evaluate((next) => {
            location.hash = next;
          }, hash);
          await page.waitFor((want) => location.hash === want || location.hash.startsWith(`${want}/`), { what: `${hash} → ${lands}` }, lands);
          await page.waitFor(() => document.querySelector("main") !== null && !document.querySelector("main [aria-busy=true]"), { what: `${hash} renders` });
          await sleep(500);
          const text = await bodyText(page);
          assert.ok(!/出错了|Something went wrong|Invalid .* response|NaN/.test(text), `${hash}: an error or NaN shows`);
          await assertNoOverflow(page, hash);
          assert.deepEqual(page.errors, [], `${hash}: the page raised errors`);
        }
      });
    });

    test("J-UI-06 Background polling: Home reads one answer; off it, Home's reads slow down and the map is not polled every 4 s", async () => {
      // No `ready` on the stream: each poll runs on its own interval.
      const prepare = (state) => {
        state.streamReady = false;
      };
      await journey("J-UI-06", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        await sleep(1_000);
        let from = Date.now();
        await sleep(11_000);
        const onHome = (pattern) => server.find(pattern).filter((entry) => entry.at >= from).length;
        assert.ok(onHome(/^\/api\/home$/) >= 2, `Home's answer is not read every few seconds on Overview (${onHome(/^\/api\/home$/)} in 11 s)`);
        // Home is one read: the raw reads it replaced are not polled for it.
        for (const [pattern, what, most] of [
          [/^\/api\/fleet$/, "the board", 1],
          [/^\/api\/attention$/, "attention", 1],
          [/^\/api\/approvals$/, "approvals", 0],
          [/^\/api\/alerts$/, "alerts", 0],
        ]) {
          assert.ok(onHome(pattern) <= most, `Overview reads ${what} ${onHome(pattern)} times in 11 s`);
        }
        for (const [hash, label] of [
          ["#/features", "能力地图"],
          ["#/hardware", "硬件监控"],
        ]) {
          await page.evaluate((next) => {
            location.hash = next;
          }, hash);
          await page.waitForText(label);
          await sleep(1_500);
          from = Date.now();
          await sleep(8_000);
          const count = (pattern) => server.find(pattern).filter((entry) => entry.at >= from).length;
          assert.ok(count(/^\/api\/home$/) <= 1, `${hash}: Home's answer is read ${count(/^\/api\/home$/)} times in 8 s off-screen`);
          assert.ok(count(/^\/api\/fleet$/) <= 1, `${hash}: the board is read ${count(/^\/api\/fleet$/)} times in 8 s off-screen`);
          assert.ok(count(/^\/api\/attention$/) <= 1, `${hash}: attention is read ${count(/^\/api\/attention$/)} times in 8 s`);
          assert.ok(count(/^\/api\/approvals$/) <= 1, `${hash}: approvals are read ${count(/^\/api\/approvals$/)} times in 8 s`);
          assert.ok(count(/^\/api\/features$/) <= 1, `${hash}: the feature map is read ${count(/^\/api\/features$/)} times in 8 s`);
          assert.ok(count(/^\/api\/hardware$/) <= 4, `${hash}: hardware is read ${count(/^\/api\/hardware$/)} times in 8 s`);
        }
      }, { prepare });
    });

    test("J-UI-07 Feature map: blocker banner shows and clears, view modes and the Coverage tab switch cleanly", async () => {
      await journey("J-UI-07", viewport, "remote-operator", "#/features", async (page) => {
        await page.waitForText("主干检查 check-web 失败");
        const pressed = (label) =>
          page.evaluate((want) => [...document.querySelectorAll("button[aria-pressed=true]")].some((b) => b.innerText.trim() === want), label);
        assert.ok(await pressed("依赖"), "Dependencies is not the default view");
        assert.ok(await page.exists('[data-spine-scroll-shell="true"]'), "no dependency view");
        await page.click({ text: "导图", selector: "button" });
        await page.waitForElement('[data-mindmap-root="true"]');
        assert.ok(await pressed("导图"));
        await assertNoOverflow(page, "mind map");
        await page.click({ text: "状态", selector: "button" });
        await page.waitForElement('section[aria-label="已上线"]');
        assert.ok(await pressed("状态"));
        await assertNoOverflow(page, "state columns");
        await page.click({ text: "覆盖", selector: "button" });
        await page.waitFor(() => location.hash === "#/features/coverage", { what: "the Coverage route" });
        await page.waitForText("文件覆盖");
        await page.waitForText("依赖真值校验");
        assert.ok(!/Invalid coverage response|无法/.test(await bodyText(page)), "the coverage panel failed");
        await assertNoOverflow(page, "coverage");
        await page.click({ text: "依赖", selector: "button" });
        await page.waitFor(() => location.hash === "#/features", { what: "back to the map" });
        await page.waitForElement('[data-spine-scroll-shell="true"]');

        // The blocker clears: the next read of the map drops the banner.
        server.state.blocker = false;
        await page.evaluate(() => {
          location.hash = "#/fleet";
        });
        await page.waitForText("待你处理");
        await page.evaluate(() => {
          location.hash = "#/features";
        });
        await page.waitFor(() => !document.body.innerText.includes("主干检查 check-web 失败") && document.querySelector("[data-spine-scroll-shell]") !== null, {
          what: "the banner to clear",
        });
        await assertNoOverflow(page, "feature map");
      });
    });

    test("J-UI-08 Master drawer and navigation: aligned header, every primary view reachable, no overflow", async () => {
      await journey("J-UI-08", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        await page.click({ label: "发消息给主控", selector: "button" });
        await page.waitForElement('aside[role=dialog] section[aria-label="发消息给主控"] textarea');
        const header = await drawerHeader(page);
        assert.equal(header.title, "向主控发消息");
        assertHeaderRow(header, "master drawer");
        assert.ok(inside(await page.rect("aside[role=dialog] textarea"), header.dialog), "the composer leaves the drawer");
        await assertNoOverflow(page, "master drawer");
        await page.click("aside[role=dialog] header button[aria-label=Close]");
        await page.waitFor(() => document.querySelector("aside[role=dialog]") === null, { what: "the drawer closes" });

        for (const [view, label] of [
          ["missions", "任务进度"],
          ["agents", "Agents"],
          ["features", "能力地图"],
          ["cost", "费用"],
          ["hardware", "硬件监控"],
          ["sessions", "会话"],
          ["fleet", "总览"],
        ]) {
          if (mobile) {
            await page.click({ label: "打开侧边导航" });
            await page.waitForElement({ label: "侧边导航栏" });
            await page.click({ text: label, selector: '[aria-label="侧边导航栏"] nav button', exact: false });
            await page.waitFor(() => document.querySelector('[aria-label="侧边导航栏"]') === null, { what: "the menu closes" });
            await page.waitFor((want) => document.querySelector("header.md\\:hidden > span")?.innerText === want, { what: `the top bar names ${label}` }, label);
          } else {
            await page.click({ text: label, selector: "aside nav button", exact: false });
            await page.waitFor((want) => document.querySelector("aside nav button[aria-current=page]")?.innerText.split("\n")[0].trim() === want, { what: `${label} is current` }, label);
          }
          await page.waitFor((want) => location.hash.startsWith(`#/${want}`), { what: `#/${view}` }, view);
          await sleep(300);
          await assertNoOverflow(page, `#/${view}`);
        }
      });
    });

    test("J-UI-09 Observe viewport (PR 2B #452): xterm DOM-renderer live stream is ack-only, 1012 drain gets a second ticket, snapshot toggle and dark ANSI palette in both page themes", async () => {
      await journey(
        "J-UI-09-observe-452",
        viewport,
        "observe-452",
        `#/agents/${OBSERVE_ADDRESS}`,
        runJUi09ObserveHappy,
      );
    });

    test("J-UI-09b Observe 403 fallback (PR 2B #452): forbidden ticket shows a disabled retry and keeps the snapshot underlay", async () => {
      await journey(
        "J-UI-09b-observe-ext-403",
        viewport,
        "observe-ext-403",
        `#/agents/${OBSERVE_EXT_ADDRESS}`,
        runJUi09ObserveForbidden,
      );
    });
  });
}
