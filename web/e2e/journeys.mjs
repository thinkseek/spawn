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
  OBSERVE_EXT_UNDERLAY_MARKER,
  OBSERVE_UNDERLAY_MARKER,
  OBSERVE_SWITCH_SCENARIO,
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
  // Tear the fixture down FIRST: its scripted WS timers (the 520 ms `size`
  // and 760 ms reconnect frames of a journey's last session) are cleared and
  // every upgrade socket destroyed here, so no frame can be written into a
  // browser peer that `browser.close()` is about to kill (that race produced
  // an uncaught write EPIPE after all journeys had passed).
  await server?.close();
  await browser?.close();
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
 * dark-terminal palette. Since R2 the pointer-transparent observe layer
 * paints NO background (the guarded snapshot stays visible through
 * connecting/fallback); the opaque dark terminal ground is the LIVE HOST's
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
  // R2: the layer is intentionally transparent; the live host owns the
  // opaque `var(--terminal)` ground that the palette is painted on.
  const hostBg = parseRgb(getComputedStyle(host).backgroundColor);
  const sectionBg = parseRgb(section ? getComputedStyle(section).backgroundColor : null);
  return {
    found: Boolean(xterm && spans.length > 0),
    renderer: xterm?.className ?? null,
    canvasCount: host.querySelectorAll("canvas").length,
    spanCount: spans.length,
    layerBg,
    hostBg,
    sectionBg,
    layerLum: luminance(layerBg),
    hostLum: luminance(hostBg),
    sectionLum: luminance(sectionBg),
    green,
    cyan,
    defaultFg,
    coloredCount: colored.length,
    coloredClasses: [...new Set(colored.map((span) => span.cls))].slice(0, 8),
  };
}

/** Assert the sampled DOM theme is the dark terminal island with the
 * normalized ANSI palette: an opaque near-black LIVE HOST surface (R2's
 * transparent observe layer is not the paint surface), pastel green/cyan
 * glyphs and light default foreground. */
function assertObserveDarkPalette(sample, where) {
  assert.ok(sample.found, `the xterm DOM surface was sampled (${where}): ${JSON.stringify(sample)}`);
  assert.ok(
    /xterm-dom-renderer-owner/.test(sample.renderer ?? ""),
    `xterm 6 paints with the DOM renderer (${where}): ${sample.renderer}`,
  );
  assert.equal(sample.canvasCount, 0, `the DOM renderer owns the surface, no canvases (${where})`);
  assert.ok(sample.hostBg && sample.hostBg.a > 0.9, `the live xterm host paints the opaque terminal ground (${where}): ${JSON.stringify(sample.hostBg)}`);
  assert.ok(
    sample.hostLum !== null && sample.hostLum < 60,
    `the terminal surface stays near-black (${where}, hostLum=${sample.hostLum})`,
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

/** J-UI-09 F2/F3/F4 page-side geometry sampler for the R2 width modes and
 * the toolbar action wrapper. Every box is a DOMRect JSON so the Node side
 * can apply the shared `inside` invariant. Self-contained for CDP. */
function sampleWidthGeometry() {
  const host = document.querySelector("[data-xterm-host]");
  const actions = document.querySelector("[data-screen-toolbar-actions]");
  const snapshot = document.querySelector("[data-screen-snapshot]");
  const section = actions?.closest("section") ?? document.querySelector("section[aria-label='终端实时屏幕']");
  if (!host || !actions) return { found: false };
  const cs = getComputedStyle(host);
  const box = (el) => (el ? el.getBoundingClientRect().toJSON() : null);
  const actionChildren = [...actions.children].map((el) => ({
    tag: el.tagName.toLowerCase(),
    role: el.getAttribute("role"),
    cls: el.className ?? "",
    box: box(el),
    visible: (() => {
      const r = el.getBoundingClientRect();
      const s = getComputedStyle(el);
      return r.width > 0 && r.height > 0 && s.visibility !== "hidden" && s.display !== "none";
    })(),
  }));
  return {
    found: true,
    font: host.getAttribute("data-xterm-font-size"),
    cols: host.getAttribute("data-xterm-cols"),
    rows: host.getAttribute("data-xterm-rows"),
    live: host.getAttribute("data-xterm-live"),
    hostClientWidth: host.clientWidth,
    hostClientHeight: host.clientHeight,
    scrollWidth: host.scrollWidth,
    clientWidth: host.clientWidth,
    scrollLeft: host.scrollLeft,
    overflowX: cs.overflowX,
    overflowY: cs.overflowY,
    minWidth: cs.minWidth,
    maxWidth: cs.maxWidth,
    visibility: cs.visibility,
    screenWidth: window.innerWidth,
    hostRect: box(host),
    sectionRect: box(section),
    actionsRect: box(actions),
    actionsClass: actions.className,
    snapshotRect: box(snapshot),
    actionChildren,
  };
}

/** J-UI-09b/09c P1-7 proof that the snapshot marker is the topmost painted
 * content at its own centre: scroll the deepest marker-bearing element to
 * the centre of its scroll port, then ask elementFromPoint what is on top.
 * The transparent pointer-none observe layer and the visibility-hidden xterm
 * host must NOT intercept the point. */
function probeSnapshotMarker(marker) {
  const snap = document.querySelector("[data-screen-snapshot]");
  if (!snap) return { found: false, reason: "no snapshot group" };
  const candidates = [...snap.querySelectorAll("pre, div, span")].filter((el) =>
    (el.textContent ?? "").includes(marker),
  );
  // Deepest (last in document order among the smallest subtree) match.
  const target = candidates.at(-1) ?? null;
  if (!target) return { found: false, reason: "marker element not found" };
  target.scrollIntoView({ block: "center", inline: "nearest" });
  const rect = target.getBoundingClientRect();
  const x = rect.x + rect.width / 2;
  const y = rect.y + rect.height / 2;
  const top = document.elementFromPoint(x, y);
  return {
    found: true,
    marker,
    x,
    y,
    targetTag: target.tagName.toLowerCase(),
    targetClass: target.className ?? "",
    targetRect: rect.toJSON(),
    topTag: top ? top.tagName.toLowerCase() : null,
    topClass: top ? (top.className ?? "").toString().slice(0, 120) : null,
    topText: top ? (top.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 80) : null,
    insideSnapshot: top ? snap.contains(top) : false,
    inObserveLayer: Boolean(top?.closest?.(".agent-observe-layer")),
    topVisibility: top ? getComputedStyle(top).visibility : null,
  };
}

/** J-UI-09 R3 P1 drop-edge sampler: at the CENTRE of the xterm host (the
 * viewport centre the brief names), read the state-bound attr and the
 * computed hide/hit-test styles, then ask elementFromPoint what is on top.
 * While data-xterm-live="0" the host must be visibility:hidden +
 * pointer-events:none (and the layer pointer-transparent), so the topmost
 * hit target must be a line box of the uncovered snapshot <pre> inside
 * [data-screen-snapshot] — never the xterm host or the observe layer. */
function probeLiveDropCoverage() {
  const host = document.querySelector("[data-xterm-host]");
  const layer = document.querySelector(".agent-observe-layer");
  const snap = document.querySelector("[data-screen-snapshot]");
  if (!host) return { found: false, reason: "no xterm host" };
  const rect = host.getBoundingClientRect();
  const x = rect.x + rect.width / 2;
  const y = rect.y + rect.height / 2;
  const top = document.elementFromPoint(x, y);
  const hostStyle = getComputedStyle(host);
  return {
    found: true,
    live: host.getAttribute("data-xterm-live"),
    x,
    y,
    hostRect: rect.toJSON(),
    hostVisibility: hostStyle.visibility,
    hostPointerEvents: hostStyle.pointerEvents,
    layerPointerEvents: layer ? getComputedStyle(layer).pointerEvents : null,
    topTag: top ? top.tagName.toLowerCase() : null,
    topClass: top ? (top.className ?? "").toString().slice(0, 120) : null,
    topText: top ? (top.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 80) : null,
    topInSnapshot: top ? Boolean(snap?.contains(top)) : false,
    topInPre: top ? Boolean(top.closest?.("pre")) : false,
    topInObserveLayer: Boolean(top?.closest?.(".agent-observe-layer")),
    topIsHostOrDescendant: Boolean(top?.closest?.("[data-xterm-host]")),
  };
}

/** Assert the R2 width-mode contract on a sampled geometry record. */
function assertWidthGeometry(geo, where, { mode, mobile }) {
  assert.ok(geo.found, `${where}: width geometry sampled: ${JSON.stringify(geo)}`);
  assert.equal(geo.cols, "160", `${where}: the PTY grid stays 160 cols regardless of width mode`);
  assert.equal(geo.rows, "32", `${where}: the PTY grid stays 32 rows regardless of width mode`);
  assert.equal(geo.live, "1", `${where}: the host is marked live`);
  assert.equal(geo.overflowX, "auto", `${where}: host overflow-x is auto`);
  assert.equal(geo.overflowY, "auto", `${where}: host overflow-y is auto`);
  assert.equal(geo.minWidth, "0px", `${where}: host min-width is 0`);
  assert.equal(geo.maxWidth, "100%", `${where}: host max-width is 100%`);
  assert.match(geo.actionsClass, /min-w-0/, `${where}: toolbar actions carry min-w-0`);
  assert.match(geo.actionsClass, /max-w-full/, `${where}: toolbar actions carry max-w-full`);
  assert.match(geo.actionsClass, /flex-wrap/, `${where}: toolbar actions wrap`);
  assert.ok(geo.sectionRect && geo.actionsRect, `${where}: section/actions rects present`);
  assert.ok(inside(geo.actionsRect, geo.sectionRect, 1), `${where}: the actions wrapper stays inside the screen section`);
  for (const child of geo.actionChildren) {
    if (!child.visible || !child.box) continue;
    assert.ok(
      inside(child.box, geo.actionsRect, 1),
      `${where}: toolbar child <${child.tag} class="${child.cls.slice(0, 60)}"> stays inside the wrapping actions box: ${JSON.stringify(child.box)} vs ${JSON.stringify(geo.actionsRect)}`,
    );
  }
  const font = Number(geo.font);
  assert.ok(Number.isFinite(font), `${where}: data-xterm-font-size is numeric: ${geo.font}`);
  if (mode === "one-to-one") {
    assert.equal(geo.font, "12", `${where}: 1:1 pins the native 12px font`);
  } else {
    assert.ok(font >= 9.5 && font <= 12, `${where}: fit font ${geo.font} is inside [9.5,12]`);
    assert.ok(Number.isInteger(font * 2), `${where}: fit font ${geo.font} is a half-step`);
    if (mobile) {
      assert.equal(geo.font, "9.5", `${where}: the 390px mobile host floor-fit clamps to 9.5`);
    }
  }
}

/** J-UI-09 happy path: the real @xterm viewport over the RFC6455 fixture
 * stream — fixed 160×32 ready/size grids, CJK+ANSI paint, ack-only frames,
 * a journey driven 1012 drain with a second ticket and the R3 drop tooth
 * (data-xterm-live="0" + hidden/pointer-none host + elementFromPoint at the
 * host centre reaching the uncovered snapshot <pre>, then attr "1" returns
 * on reconnect), a post-ready 1000 terminal-exit fallback that UNMOUNTS the
 * layer/host with an enabled strip Retry and ticket #3 recovery, Snapshot/Live
 * toggling with unmount/1000 close and ticket #4, the R2 width-mode geometry
 * (fit half-step band vs pinned 12px 1:1 with host horizontal scroll and
 * the F4 wrapping toolbar), the Direct Keyboard guarded-snapshot handoff
 * (P1-1/P1-2), the xterm 6 DOM-renderer dark surface with the normalized
 * ANSI palette in both page themes, and the bilingual segmented toggle/badge. */
async function runJUi09ObserveHappy(page, mobile) {
  // 1. Boot: dynamic xterm chunk -> Terminal open -> ticket #1 -> WS ->
  //    ready (160x32) -> scripted CJK/ANSI marker -> size (160x32). R2
  //    fixes the fixture grid at 160x32 so the width teeth are deterministic.
  await page.waitFor(
    () => {
      const host = document.querySelector("[data-xterm-host]");
      return host?.getAttribute("data-xterm-cols") === "160" && host?.getAttribute("data-xterm-rows") === "32";
    },
    { timeout: 20_000, what: "xterm ready grid 160x32 (ready frame)" },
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
  // The 520ms size frame re-asserts the same 160x32 grid; wait past it and
  // confirm the hook attrs stay stable (width mode never resizes the PTY).
  await sleep(650);
  const stableGrid = await page.evaluate(() => {
    const host = document.querySelector("[data-xterm-host]");
    return {
      cols: host?.getAttribute("data-xterm-cols"),
      rows: host?.getAttribute("data-xterm-rows"),
      buffer: host?.getAttribute("data-xterm-buffer") ?? "",
    };
  });
  assert.equal(stableGrid.cols, "160", "the size frame keeps 160 cols");
  assert.equal(stableGrid.rows, "32", "the size frame keeps 32 rows");
  assert.ok(stableGrid.buffer.includes("CJK-中文-MARKER-452"), "CJK marker survives the size frame");
  assert.ok(stableGrid.buffer.includes("ANSI-MARKER-452"), "ANSI marker survives the size frame");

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

  // 2b. P2-2 + #558 wire contract: the ticket POST is query-free, sends Accept:
  //     application/json, and for an operator + controllable carrier sends
  //     the strict `{"mode":"interactive"}` JSON body (the fixture server
  //     downgrades the ticket to `mode:"observe"`), and the WS offer is the
  //     exact two-entry list (stable subprotocol + ticket entry).
  const ticketPosts = server.find(/\/attach-ticket$/, "POST");
  assert.equal(ticketPosts.length, 1, "exactly one ticket POST before the drain");
  const firstTicketPost = ticketPosts[0];
  assert.equal(firstTicketPost.search, "", "the ticket POST URL carries no query string");
  assert.match(
    String(firstTicketPost.headers.accept ?? ""),
    /application\/json/,
    `the ticket POST Accepts application/json: ${JSON.stringify(firstTicketPost.headers)}`,
  );
  assert.equal(
    firstTicketPost.headers["content-type"],
    "application/json",
    "an operator ticket POST for a controllable terminal carries application/json",
  );
  assert.deepEqual(
    firstTicketPost.body,
    { mode: "interactive" },
    "the ticket POST body strictly requests interactive mode",
  );
  assert.equal(server.attach.tickets.length, 1, "the fixture minted one ticket");
  const firstTicket = server.attach.tickets[0];
  assert.equal(firstTicket.address, OBSERVE_ADDRESS, "ticket #1 is for the observe address");
  assert.match(firstTicket.ticket, /^[A-Za-z0-9_-]{16,}$/, "the minted ticket is a non-empty token");
  assert.deepEqual(
    server.attach.upgrades[0].offered,
    ["spawn-terminal.v1", `spawn-attach-ticket-${firstTicket.ticket}`],
    "the upgrade offers exactly [spawn-terminal.v1, spawn-attach-ticket-<ticket>]",
  );
  assert.equal(
    server.attach.upgrades[0].path,
    `/api/agents/${OBSERVE_ADDRESS}/attach`,
    "the upgrade path is the scoped attach endpoint",
  );

  // 3. Journey-driven 1012 drain of session 1: the controller classifies
  //    1012 as a transient drain and reconnects with a fresh ticket (#2),
  //    whose scripted marker carries the second-ticket assertion.
  const drainedId = server.attach.drainOldestSession();
  assert.equal(drainedId, 1, "drained the oldest open session (id 1)");

  // R3 P1 tooth (drop edge on the STILL-MOUNTED host): the 1012 close task
  // routes through scheduleReconnect -> emitState("reconnecting"), and the
  // viewport's single emitState funnel binds data-xterm-live="0" in the same
  // synchronous call. The first backoff is 250ms + 0..250ms jitter, so the
  // "0" window is long enough to poll and probe. The CSS [data-xterm-live="0"]
  // rule must hide the frozen opaque xterm (visibility:hidden) and remove it
  // from hit-testing (pointer-events:none); elementFromPoint at the host
  // centre must then reach a <pre> line box of the uncovered snapshot
  // underlay — the exact P1 defect was the stale live="1" frozen host
  // covering/intercepting the snapshot through recovery.
  await page.waitFor(
    () => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-live") === "0",
    { timeout: 5_000, what: "data-xterm-live drops to 0 on the 1012 reconnect edge" },
  );
  const dropProbe = await page.evaluate(probeLiveDropCoverage);
  assert.equal(dropProbe.live, "0", `drop probe sampled attr 0: ${JSON.stringify(dropProbe)}`);
  assert.equal(
    dropProbe.hostVisibility,
    "hidden",
    `the dropped xterm host is visibility:hidden: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.hostPointerEvents,
    "none",
    `the dropped xterm host is pointer-events:none: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.layerPointerEvents,
    "none",
    `the observe layer stays pointer-transparent: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.topInSnapshot,
    true,
    `elementFromPoint at the host centre stays inside [data-screen-snapshot]: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.topInPre,
    true,
    `elementFromPoint at the viewport centre hits the uncovered snapshot <pre> line box: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.topInObserveLayer,
    false,
    `the centre point is not intercepted by the observe layer/host: ${JSON.stringify(dropProbe)}`,
  );
  assert.equal(
    dropProbe.topIsHostOrDescendant,
    false,
    `elementFromPoint never returns the hidden xterm host subtree: ${JSON.stringify(dropProbe)}`,
  );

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
  // R3 P1 recovery half of the drop tooth: the reconnect ready re-emits
  // live through the funnel and the attr returns to "1" (host visible and
  // hit-testable again) on the SAME mounted viewport.
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 15_000, what: "data-xterm-live returns to 1 on the 1012 reconnect ready" },
  );

  // 3c. R3 P1 UNMOUNT tooth — a post-ready 1000 terminal-exit close of the
  //     current session (session 2, the 1012 reconnect's session) is
  //     classified terminal_exited with autoReconnect:false. The panel must
  //     UNMOUNT the observe layer and xterm host even though this viewport
  //     previously reached ready (the R2 bug kept the fallback layer tagged
  //     fallback with the frozen host in the tree). The compact strip owns
  //     recovery with an enabled Retry; the snapshot underlay is the sole
  //     screen and its marker is the topmost hit target. Clicking Retry
  //     bumps the scoped generation, mints ticket #3 and remounts a fresh
  //     viewport that returns to data-xterm-live="1".
  const exitId = server.attach.drainOldestSession(1000, "fixture: terminal exited");
  assert.equal(exitId, 2, "drained the post-reconnect oldest open session (id 2) with a 1000 terminal exit");
  await page.waitFor(
    () => {
      const strip = document.querySelector("[data-attach-fallback]");
      return (
        strip?.getAttribute("data-attach-state") === "fallback" &&
        strip?.getAttribute("data-attach-reason") === "terminal_exited"
      );
    },
    { timeout: 10_000, what: "the terminal_exited fallback strip is tagged" },
  );
  await page.waitFor(
    () =>
      document.querySelector(".agent-observe-layer") === null &&
      document.querySelector("[data-xterm-host]") === null,
    { timeout: 8_000, what: "the observe layer/host unmount on terminal_exited fallback" },
  );
  const exitProbe = await page.evaluate(probeSnapshotMarker, OBSERVE_UNDERLAY_MARKER);
  assert.ok(exitProbe.found, `the underlay marker is probeable after the exit unmount: ${JSON.stringify(exitProbe)}`);
  assert.equal(
    exitProbe.insideSnapshot,
    true,
    `the snapshot marker stays inside [data-screen-snapshot] after the exit: ${JSON.stringify(exitProbe)}`,
  );
  assert.equal(
    exitProbe.inObserveLayer,
    false,
    `no observe layer covers the marker after the exit unmount: ${JSON.stringify(exitProbe)}`,
  );
  const retryState = await page.evaluate(() => {
    const button = document.querySelector("[data-attach-fallback-retry]");
    return {
      exists: Boolean(button),
      disabled: button?.disabled ?? null,
      text: button?.textContent?.trim() ?? "",
    };
  });
  assert.equal(retryState.exists, true, "the terminal_exited strip renders its Retry button");
  assert.equal(
    retryState.disabled,
    false,
    `the strip Retry is enabled for terminal_exited: ${JSON.stringify(retryState)}`,
  );
  await page.click("[data-attach-fallback-retry]");
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 20_000, what: "the terminal-exit Retry remount reaches live data-xterm-live=1" },
  );
  await waitForAttach(
    () => server.attach.tickets.length >= 3,
    "the terminal-exit Retry ticket (#3)",
    15_000,
  );
  assert.equal(server.attach.tickets[2].address, OBSERVE_ADDRESS, "Retry ticket #3 is for the observe address");
  assert.equal(
    server.attach.upgrades.filter((upgrade) => upgrade.accepted).length,
    3,
    "three accepted upgrades after the terminal-exit Retry",
  );
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "CJK marker repaints after the terminal-exit Retry" },
    "CJK-中文-MARKER-452",
  );
  await assertNoOverflow(page, "J-UI-09 terminal-exit fallback + Retry");

  // 4. Switch to Snapshot: the observe layer unmounts (the viewport cleanup
  //    closes the socket with 1000) and the polled snapshot underlay is the
  //    visible surface carrying the fixture marker. The 3c 1000 exit already
  //    completed the close handshake on session 2 (the browser echoes the
  //    server's 1000), so the client-close wait is baseline-count based.
  const close1000BeforeSnapshot = server.attach.sessions.filter(
    (session) => session.clientCloseCode === 1000,
  ).length;
  await page.click('[data-observe-mode="snapshot"]');
  await page.waitForText(OBSERVE_UNDERLAY_MARKER, { timeout: 8_000 });
  await page.waitFor(
    () => document.querySelector(".agent-observe-layer") === null,
    { timeout: 8_000, what: "the observe layer unmounted in Snapshot mode" },
  );
  await waitForAttach(
    () =>
      server.attach.sessions.filter((session) => session.clientCloseCode === 1000).length >=
      close1000BeforeSnapshot + 1,
    "a client-initiated 1000 close when switching to Snapshot",
    10_000,
  );
  await assertNoOverflow(page, "J-UI-09 snapshot mode");

  // 5. Back to Live: a fresh viewport mounts, mints ticket #4 (tickets #1
  //    boot, #2 1012 reconnect, #3 terminal-exit Retry) and opens session 4
  //    and paints the marker again. The DOM renderer must show the opaque
  //    dark terminal surface with the normalized green/cyan ANSI runs.
  await page.click('[data-observe-mode="live"]');
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 20_000, what: "the remounted xterm reached its ready frame" },
  );
  await waitForAttach(() => server.attach.tickets.length >= 4, "the post-Snapshot-toggle Live ticket (#4)", 15_000);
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
    lightSample.hostBg.css,
    darkSample.hostBg.css,
    "the terminal host surface background is unchanged by the page theme",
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

  // 8. R2 P1-4/F2/F3/F4: width modes are presentation-only. Default "fit"
  //    resolves a half-step font inside [9.5,12] from the real host width
  //    and the fixed 160-col grid; "1:1" pins 12px and lets the HOST scroll
  //    horizontally. Neither mode changes data-xterm-cols/rows (the PTY
  //    grid stays 160x32), and the toolbar actions wrapper wraps inside the
  //    screen card with every direct child contained.
  const fitGeo0 = await page.evaluate(sampleWidthGeometry);
  assertWidthGeometry(fitGeo0, "J-UI-09 default fit", { mode: "fit", mobile });

  await page.click('[data-radio-value="one-to-one"]');
  await page.waitFor(
    () => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-font-size") === "12",
    { timeout: 8_000, what: "1:1 mode pins data-xterm-font-size to 12" },
  );
  await page.frames(2);
  const oneToOneGeo = await page.evaluate(sampleWidthGeometry);
  assertWidthGeometry(oneToOneGeo, "J-UI-09 one-to-one", { mode: "one-to-one", mobile });
  assert.equal(
    await page.evaluate(
      () => document.querySelector('[data-radio-value="one-to-one"]')?.getAttribute("aria-checked"),
    ),
    "true",
    "the 1:1 radio is checked",
  );
  // The fixed 12px/160-col grid (~1150px of cells) is wider than the host
  // at both the 1440 and 390 viewports: the HOST itself is the horizontal
  // scroll port (the page must never scroll sideways — asserted below).
  assert.ok(
    oneToOneGeo.scrollWidth > oneToOneGeo.clientWidth + 1,
    `1:1 fixed 160x32 @12px overflows the host horizontally (scrollWidth=${oneToOneGeo.scrollWidth}, clientWidth=${oneToOneGeo.clientWidth}, font=${oneToOneGeo.font}, screen=${oneToOneGeo.screenWidth})`,
  );
  const scroll = await page.evaluate(() => {
    const host = document.querySelector("[data-xterm-host]");
    host.scrollLeft = 240;
    return { read: host.scrollLeft, max: host.scrollWidth - host.clientWidth };
  });
  assert.ok(
    scroll.read > 0,
    `the 1:1 host advances its horizontal scrollLeft (read=${scroll.read}, max=${scroll.max})`,
  );
  await page.evaluate(() => {
    document.querySelector("[data-xterm-host]").scrollLeft = 0;
  });

  await page.click('[data-radio-value="fit"]');
  await page.waitFor(
    () => {
      const value = document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-font-size");
      return value !== null && /^\d+(\.5)?$/.test(value) && Number(value) >= 9.5 && Number(value) <= 12;
    },
    { timeout: 8_000, what: "fit mode re-resolves a half-step font in [9.5,12]" },
  );
  await page.frames(2);
  const fitGeo1 = await page.evaluate(sampleWidthGeometry);
  assertWidthGeometry(fitGeo1, "J-UI-09 back to fit", { mode: "fit", mobile });
  assert.equal(
    await page.evaluate(
      () => document.querySelector('[data-radio-value="fit"]')?.getAttribute("aria-checked"),
    ),
    "true",
    "the Fit radio is checked again",
  );
  await assertNoOverflow(page, "J-UI-09 width modes");

  // 9. R2 P1-1/P1-2: Direct Keyboard hands the active screen to the guarded
  //    snapshot group — the xterm layer unmounts (its controller stops the
  //    socket with 1000), the exact bilingual hint is tagged, and the
  //    snapshot group becomes the tab/click target (role=group, tabIndex 0,
  //    aria-describedby). No new ticket/upgrade is minted while the guarded
  //    snapshot owns the screen.
  const ticketsBeforeKbd = server.attach.tickets.length;
  const upgradesBeforeKbd = server.attach.upgrades.length;
  const close1000BeforeKbd = server.attach.sessions.filter((session) => session.clientCloseCode === 1000).length;
  await page.click("[data-direct-kbd-toggle]");
  await page.waitForElement("[data-direct-kbd-snapshot-hint]", { timeout: 8_000 });
  const hintText = await page.evaluate(
    () => document.querySelector("[data-direct-kbd-snapshot-hint]")?.textContent?.trim() ?? "",
  );
  // This journey boots with locale=zh, so tr() renders the zh arm of the
  // exact bilingual pair the R2 brief prescribes:
  // tr(locale, "直接键盘使用校验快照", "Direct kbd uses guarded snapshot").
  // The English arm is locked by the AgentScreenPanel source-scan unit test.
  assert.equal(
    hintText,
    "直接键盘使用校验快照",
    `the Direct-Kbd snapshot hint renders the exact zh copy under locale=zh: ${hintText}`,
  );
  await page.waitFor(
    () => document.querySelector(".agent-observe-layer") === null && document.querySelector("[data-xterm-host]") === null,
    { timeout: 8_000, what: "the xterm layer/host unmounts for Direct Keyboard" },
  );
  const snapshotA11y = await page.evaluate(() => {
    const snap = document.querySelector("[data-screen-snapshot]");
    return {
      tabIndex: snap?.getAttribute("tabindex"),
      role: snap?.getAttribute("role"),
      describedby: snap?.getAttribute("aria-describedby"),
    };
  });
  assert.equal(snapshotA11y.tabIndex, "0", "the guarded snapshot is a tab stop in Direct Keyboard mode");
  assert.equal(snapshotA11y.role, "group", "the guarded snapshot keeps role=group");
  assert.ok(Boolean(snapshotA11y.describedby), "the snapshot group is described by the Direct Keyboard hint");
  await page.click("[data-screen-snapshot]");
  await page.waitFor(
    () => document.activeElement === document.querySelector("[data-screen-snapshot]"),
    { timeout: 5_000, what: "clicking the guarded snapshot moves focus to it" },
  );
  await page.frames(2);
  await sleep(400);
  assert.equal(
    server.attach.tickets.length,
    ticketsBeforeKbd,
    "Direct Keyboard mints no new ticket while the guarded snapshot owns the screen",
  );
  assert.equal(
    server.attach.upgrades.length,
    upgradesBeforeKbd,
    "Direct Keyboard opens no new upgrade while the guarded snapshot owns the screen",
  );
  await waitForAttach(
    () => server.attach.sessions.filter((session) => session.clientCloseCode === 1000).length >= close1000BeforeKbd + 1,
    "the Direct Keyboard unmount closes the live socket with 1000",
    10_000,
  );

  // Escape leaves Direct Keyboard: the hint and pressed state clear and the
  // Live layer remounts with a fresh ticket for the same scoped address.
  await page.press("Escape");
  await page.waitFor(
    () => document.querySelector("[data-direct-kbd-snapshot-hint]") === null,
    { timeout: 8_000, what: "the Direct Keyboard hint disappears after Escape" },
  );
  await page.waitFor(
    () => document.querySelector("[data-direct-kbd-toggle]")?.getAttribute("aria-pressed") === "false",
    { timeout: 5_000, what: "the Direct Keyboard toggle is unpressed after Escape" },
  );
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 20_000, what: "the Live xterm layer remounts after Direct Keyboard" },
  );
  await waitForAttach(
    () => server.attach.tickets.length >= ticketsBeforeKbd + 1,
    "the post-Direct-Kbd Live ticket",
    15_000,
  );
  assert.equal(server.attach.tickets.at(-1).address, OBSERVE_ADDRESS, "the remounted Live ticket is for the same address");
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "marker repainted after the Direct-Kbd remount" },
    "CJK-中文-MARKER-452",
  );

  await assertNoOverflow(page, "J-UI-09 direct-kbd handoff");

  // Leave the shared browser profile's theme choice at the default so later
  // journeys (notably the mobile J-UI-09 in the same process) start clean.
  await resetObserveTheme(page);
}

/** J-UI-09b: an external terminal whose attach ticket is refused with 403
 * lands on the R2 compact inline notice strip tagged fallback /
 * ticket_forbidden with NO Retry button (canRetry=false; the toolbar Retry
 * exists but is disabled), never opens a WS or retries, keeps the guarded
 * snapshot underlay visible/uncovered/topmost at the marker point, and
 * keeps polling the snapshot on the default 2000ms cadence. */
async function runJUi09ObserveForbidden(page) {
  await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
  await page.waitFor(
    () => {
      const strip = document.querySelector("[data-attach-fallback]");
      // R3 P1: a non-retryable ticket fallback unmounts the observe layer
      // and xterm host entirely (the layer no longer carries a fallback tag);
      // only the compact strip owns the failure UI.
      return (
        strip?.getAttribute("data-attach-notice") === "fallback" &&
        strip?.getAttribute("data-attach-reason") === "ticket_forbidden" &&
        document.querySelector("[data-observe-layer]") === null &&
        document.querySelector("[data-xterm-host]") === null
      );
    },
    { timeout: 10_000, what: "the compact strip is tagged ticket_forbidden and the fallback layer/host unmounted (R3 P1)" },
  );
  const stripClass = await page.evaluate(
    () => document.querySelector("[data-attach-fallback]")?.className ?? "",
  );
  assert.match(stripClass, /agent-observe-notice/, "the R2 fallback is the compact inline notice strip");
  const text = await bodyText(page);
  assert.ok(
    text.includes("403"),
    `the forbidden notice names the 403 status: ${text.replace(/\s+/g, " ").slice(0, 300)}`,
  );
  const retryState = await page.evaluate(() => ({
    toolbar: document.querySelector("[data-attach-retry]")?.disabled ?? null,
    stripRetry: document.querySelector("[data-attach-fallback-retry]") ?? null,
  }));
  assert.equal(retryState.toolbar, true, "the toolbar Retry is disabled for a non-retryable 403");
  assert.equal(
    retryState.stripRetry,
    null,
    "the compact strip omits its Retry button when canRetry is false (403)",
  );

  await waitForAttach(() => server.find(/\/attach-ticket$/, "POST").length >= 1, "the forbidden ticket POST", 10_000);
  const forbiddenPosts = server.find(/\/attach-ticket$/, "POST");
  assert.equal(forbiddenPosts.length, 1, "exactly one ticket POST: the 403 classification has no auto-reconnect");
  const forbiddenPost = forbiddenPosts[0];
  assert.equal(forbiddenPost.path, `/api/agents/${OBSERVE_EXT_ADDRESS}/attach-ticket`);
  assert.equal(forbiddenPost.search, "", "the forbidden ticket POST is query-free");
  assert.match(
    String(forbiddenPost.headers.accept ?? ""),
    /application\/json/,
    `the forbidden ticket POST Accepts application/json: ${JSON.stringify(forbiddenPost.headers)}`,
  );
  assert.equal(
    forbiddenPost.headers["content-type"],
    "application/json",
    "the operator ticket POST carries application/json",
  );
  assert.deepEqual(
    forbiddenPost.body,
    { mode: "interactive" },
    "the ticket POST body strictly requests interactive mode",
  );
  assert.equal(server.attach.tickets.length, 0, "the 403 ticket route never mints a ticket");
  assert.equal(server.attach.upgrades.length, 0, "no WebSocket upgrade is attempted after a 403 ticket");
  assert.deepEqual(server.attach.violations, [], "the attach simulator recorded no protocol violations");

  await page.waitForText(OBSERVE_UNDERLAY_MARKER, { timeout: 8_000 });
  // P1-7: the snapshot marker is the topmost element at its own centre — the
  // deleted opaque overlay is gone and the hidden xterm host/layer cannot
  // cover or intercept the guarded snapshot.
  const probe = await page.evaluate(probeSnapshotMarker, OBSERVE_UNDERLAY_MARKER);
  assert.ok(probe.found, `the underlay marker element is probeable: ${JSON.stringify(probe)}`);
  assert.ok(probe.insideSnapshot, `elementFromPoint at the marker stays inside [data-screen-snapshot]: ${JSON.stringify(probe)}`);
  assert.equal(probe.inObserveLayer, false, `the marker point is not covered by the observe layer: ${JSON.stringify(probe)}`);
  assert.ok(probe.topTag, `elementFromPoint returned a top element: ${JSON.stringify(probe)}`);

  // P1-7 cadence: effective state is fallback (!= live), so the snapshot
  // poll runs at the default 2000ms interval. Every consecutive recorded
  // GET gap must sit inside a generous scheduling window around 2s.
  const snapshotRequests = () =>
    server.find(new RegExp(`/api/agents/${OBSERVE_EXT_ADDRESS}/snapshot$`), "GET");
  await waitForAttach(() => snapshotRequests().length >= 4, "four 2s snapshot cadence samples", 12_000);
  const snaps = snapshotRequests()
    .map((entry) => entry.at)
    .sort((a, b) => a - b);
  for (let i = 1; i < snaps.length; i += 1) {
    const gap = snaps[i] - snaps[i - 1];
    assert.ok(
      gap >= 1_500 && gap <= 3_200,
      `snapshot poll gap ${gap}ms between samples ${i - 1}..${i} is the 2000ms default cadence`,
    );
  }
  await assertNoOverflow(page, "J-UI-09b 403 fallback");
}

/** J-UI-09c (R2 P1-3): the scoped {address,generation} reset. In the
 * two-agent `observe-switch-452` roster the deep-linked external A
 * (`observe-ext-403`, ticket 403, distinct underlay marker) shows the compact
 * fallback; selecting the live Spawn-managed B (`observe-452`, 160×32)
 * clears the fallback, mints exactly one B ticket/upgrade and paints the
 * CJK marker. On mobile the list is reached via the Back button first. */
async function runJUi09SwitchScope(page, mobile) {
  // A: deep-linked external 403 with its OWN distinct underlay marker.
  await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
  await page.waitFor(
    () =>
      document.querySelector("[data-attach-fallback]")?.getAttribute("data-attach-reason") === "ticket_forbidden",
    { timeout: 10_000, what: "A's strip is ticket_forbidden" },
  );
  await page.waitForText(OBSERVE_EXT_UNDERLAY_MARKER, { timeout: 8_000 });
  const probeA = await page.evaluate(probeSnapshotMarker, OBSERVE_EXT_UNDERLAY_MARKER);
  assert.ok(probeA.found, `A's distinct underlay marker is probeable: ${JSON.stringify(probeA)}`);
  assert.ok(probeA.insideSnapshot, `A marker point stays in the snapshot: ${JSON.stringify(probeA)}`);
  assert.equal(probeA.inObserveLayer, false, `A marker is not covered by the layer: ${JSON.stringify(probeA)}`);
  const aPosts = server.find(/\/attach-ticket$/, "POST");
  assert.equal(aPosts.length, 1, "exactly one ticket POST for A");
  assert.equal(aPosts[0].path, `/api/agents/${OBSERVE_EXT_ADDRESS}/attach-ticket`);
  assert.equal(server.attach.tickets.length, 0, "A's 403 mints no ticket");
  assert.equal(server.attach.upgrades.length, 0, "A opens no upgrade");
  await assertNoOverflow(page, "J-UI-09c A fallback");

  if (mobile) {
    // The deep link opens the mobile detail pane; Back reveals the list.
    await page.click("[data-mobile-back]");
    await page.waitForElement(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`, { timeout: 8_000 });
    await page.frames(2);
  }

  // Select B from the terminal list (desktop: already visible in the sidebar).
  await page.click(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`);
  await page.waitFor(
    () => {
      const host = document.querySelector("[data-xterm-host]");
      return (
        host?.getAttribute("data-xterm-live") === "1" &&
        host?.getAttribute("data-xterm-cols") === "160" &&
        host?.getAttribute("data-xterm-rows") === "32"
      );
    },
    { timeout: 20_000, what: "B's viewport reaches live 160x32 after the scope switch" },
  );
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "B's CJK marker paints after the scope switch" },
    "CJK-中文-MARKER-452",
  );
  await page.waitFor(
    () => document.querySelector("[data-attach-fallback]") === null,
    { timeout: 8_000, what: "A's fallback strip clears when the scope moves to live B" },
  );
  await waitForAttach(() => server.attach.tickets.length >= 1, "B's ticket after the scope switch", 15_000);
  assert.equal(server.attach.tickets.length, 1, "exactly one minted ticket (B; A was 403)");
  assert.equal(server.attach.tickets[0].address, OBSERVE_ADDRESS, "the minted ticket is scoped to B");
  const acceptedB = server.attach.upgrades.filter((upgrade) => upgrade.accepted);
  assert.equal(acceptedB.length, 1, "exactly one accepted upgrade (B)");
  assert.equal(acceptedB[0].address, OBSERVE_ADDRESS, "the accepted upgrade is scoped to B");
  assert.equal(acceptedB[0].path, `/api/agents/${OBSERVE_ADDRESS}/attach`);
  const allPosts = server.find(/\/attach-ticket$/, "POST");
  assert.equal(allPosts.length, 2, "two ticket POSTs total: A 403 then B 200");
  assert.deepEqual(server.attach.violations, [], `no protocol violations across the scope switch: ${JSON.stringify(server.attach.violations)}`);
  // A's distinct marker must not linger in B's live surface; the snapshot
  // underlay for B carries the 452 marker instead.
  const body = await bodyText(page);
  assert.ok(!body.includes(OBSERVE_EXT_UNDERLAY_MARKER), "A's external underlay marker is gone after switching to B");
  await assertNoOverflow(page, "J-UI-09c B live");
}

/** J-UI-09d (R2 P1-8): responsive visibility gate. A bare `#/agents` load on
 * mobile auto-selects the first roster row (A) WITHOUT opening the detail
 * pane, so no viewport mounts and zero attach traffic occurs. Tapping B
 * opens the detail + live viewport; Back unmounts it and closes the socket
 * 1000; re-tapping B remounts with a fresh ticket. Desktop gets the same
 * scope-switch coverage from a bare list (A auto-selected -> 403 -> B). */
async function runJUi09MobileVisibility(page, mobile) {
  if (!mobile) {
    // Desktop bare list: auto-select agents[0] = A (the 403 external).
    await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
    await page.waitFor(
      () =>
        document.querySelector("[data-attach-fallback]")?.getAttribute("data-attach-reason") === "ticket_forbidden",
      { timeout: 10_000, what: "desktop bare list auto-selects A and shows its 403 strip" },
    );
    await waitForAttach(() => server.find(/\/attach-ticket$/, "POST").length >= 1, "A's auto-selected ticket POST", 10_000);
    assert.equal(server.find(/\/attach-ticket$/, "POST").length, 1);
    assert.equal(server.attach.upgrades.length, 0, "A's 403 opens no upgrade");
    await page.click(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`);
    await page.waitFor(
      () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
      { timeout: 20_000, what: "desktop row tap opens B live" },
    );
    await waitForAttach(() => server.attach.tickets.length === 1, "one B ticket", 15_000);
    assert.equal(server.attach.tickets[0].address, OBSERVE_ADDRESS);
    await page.waitFor(
      (needle) =>
        (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
      { timeout: 15_000, what: "B marker on desktop bare-list flow" },
      "CJK-中文-MARKER-452",
    );
    await assertNoOverflow(page, "J-UI-09d desktop bare list");
    return;
  }

  // Mobile bare `#/agents`: the terminal list is shown with both rows and
  // the auto-selected A stays in the hidden detail pane — no viewport.
  await page.waitFor(
    () => document.querySelectorAll("[data-agent-row-address]").length >= 2,
    { timeout: 15_000, what: "the two-agent terminal list renders on mobile" },
  );
  await page.frames(2);
  await sleep(1_200);
  assert.equal(server.find(/\/attach-ticket$/, "POST").length, 0, "mobile bare list sends no ticket POST");
  assert.equal(server.attach.upgrades.length, 0, "mobile bare list opens no upgrade");
  assert.equal(await page.evaluate(() => document.querySelector("[data-xterm-host]") === null), true, "mobile bare list mounts no xterm host");
  await assertNoOverflow(page, "J-UI-09d mobile bare list");

  // Tap B: detail pane opens, viewport mounts, one ticket + upgrade + marker.
  await page.click(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`);
  await page.waitFor(
    () => {
      const host = document.querySelector("[data-xterm-host]");
      return host?.getAttribute("data-xterm-live") === "1" && host?.getAttribute("data-xterm-cols") === "160";
    },
    { timeout: 20_000, what: "mobile tap B mounts the live 160-col viewport" },
  );
  await waitForAttach(() => server.attach.tickets.length === 1, "the first B ticket after tap", 15_000);
  assert.equal(server.attach.tickets[0].address, OBSERVE_ADDRESS);
  await waitForAttach(() => server.attach.upgrades.filter((u) => u.accepted).length === 1, "one accepted B upgrade", 10_000);
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "B CJK marker after mobile tap" },
    "CJK-中文-MARKER-452",
  );
  await assertNoOverflow(page, "J-UI-09d mobile B live");

  // Back: detail closes, the gated viewport unmounts and its socket closes
  // with 1000; the list rows return.
  await page.click("[data-mobile-back]");
  await page.waitFor(
    () => document.querySelector("[data-xterm-host]") === null,
    { timeout: 8_000, what: "Back unmounts the mobile viewport" },
  );
  await waitForAttach(
    () => server.attach.sessions.some((session) => session.clientCloseCode === 1000),
    "Back closes the B socket with 1000",
    10_000,
  );
  await page.waitForElement(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`, { timeout: 8_000 });
  await assertNoOverflow(page, "J-UI-09d mobile Back list");

  // Re-tap B: a fresh viewport/ticket/upgrade (generation remount).
  await page.click(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`);
  await page.waitFor(
    () => document.querySelector("[data-xterm-host][data-xterm-live='1']") !== null,
    { timeout: 20_000, what: "re-tap B remounts the live viewport" },
  );
  await waitForAttach(() => server.attach.tickets.length === 2, "the second B ticket after re-tap", 15_000);
  assert.equal(server.attach.tickets[1].address, OBSERVE_ADDRESS, "the re-tap ticket is for B");
  await waitForAttach(() => server.attach.upgrades.filter((u) => u.accepted).length === 2, "two accepted B upgrades after re-tap", 10_000);
  await page.waitFor(
    (needle) =>
      (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(needle),
    { timeout: 15_000, what: "B marker after the mobile re-tap remount" },
    "CJK-中文-MARKER-452",
  );
  await assertNoOverflow(page, "J-UI-09d mobile re-tap B");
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

    test("J-UI-09 Observe viewport (PR 2B #452 R3): 160x32 grid, strict ticket contract, ack-only stream, 1012 drain drop-hit-test + live recovery, post-ready 1000 terminal-exit unmount + Retry ticket, snapshot toggle, width geometry + F4 wrap, Direct Keyboard guarded snapshot, dark ANSI palette in both themes", async () => {
      await journey(
        "J-UI-09-observe-452",
        viewport,
        "observe-452",
        `#/agents/${OBSERVE_ADDRESS}`,
        (page) => runJUi09ObserveHappy(page, mobile),
      );
    });

    test("J-UI-09b Observe 403 fallback (PR 2B #452 R2): compact non-retryable strip, uncovered marker via elementFromPoint, strict ticket headers, 2s snapshot cadence", async () => {
      await journey(
        "J-UI-09b-observe-ext-403",
        viewport,
        "observe-ext-403",
        `#/agents/${OBSERVE_EXT_ADDRESS}`,
        runJUi09ObserveForbidden,
      );
    });

    test("J-UI-09c Observe scope switch (PR 2B R2 P1-3): 403 agent A fallback clears when the scoped selection moves to live B", async () => {
      await journey(
        "J-UI-09c-switch-scope",
        viewport,
        OBSERVE_SWITCH_SCENARIO,
        `#/agents/${OBSERVE_EXT_ADDRESS}`,
        (page) => runJUi09SwitchScope(page, mobile),
      );
    });

    test("J-UI-09d Observe responsive visibility (PR 2B R2 P1-8): mobile bare list opens no socket; tap/Back/re-tap gate the viewport", async () => {
      await journey(
        "J-UI-09d-mobile-visibility",
        viewport,
        OBSERVE_SWITCH_SCENARIO,
        "#/agents",
        (page) => runJUi09MobileVisibility(page, mobile),
      );
    });
  });
}
