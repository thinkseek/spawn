// Browser journeys J-UI-01..J-UI-10 (desktop 1440×900 + mobile 390×844) over headless CDP.

import assert from "node:assert/strict";
import { mkdirSync, readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { after, before, describe, test } from "node:test";

import { VIEWPORTS, findChrome, launchBrowser } from "./cdp.mjs";
import {
  DEEP_CHILD_TITLE, OBSERVE_ADDRESS, OBSERVE_EXT_ADDRESS, OBSERVE_EXT_UNDERLAY_MARKER,
  OBSERVE_SWITCH_SCENARIO, OBSERVE_UNDERLAY_MARKER, PROMPTED, RAW_ARCHIVE_PROMPT, RAW_ARCHIVE_REPLY, SUPERVISOR, WORKER,
} from "./fixtures.mjs";
import { startFixtureServer } from "./fixture-server.mjs";
import {
  aboveFold,
  alignedRow,
  cardBoundaryEscapes,
  innerHorizontalOverflows,
  inside,
  noHorizontalOverflow,
  noneOverlap,
  unobstructed,
} from "./geometry.mjs";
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
after(async () => { await server?.close(); await browser?.close(); });

async function journey(name, viewport, scenario, hash, run, { locale = "zh", prepare = null } = {}) {
  server.setScenario(scenario);
  prepare?.(server.state);
  const page = await browser.newPage(viewport);
  try {
    await page.beforeLoad(
      `try { if (!sessionStorage.getItem("__e2e_init")) { localStorage.clear(); sessionStorage.setItem("__e2e_init", "1"); }` +
        ` localStorage.setItem("spawn.locale", ${JSON.stringify(locale)}); } catch {}`,
    );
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

const bodyText = (page) => page.evaluate(() => document.body.innerText);
const setHash = (page, next) => page.evaluate((h) => { location.hash = h; }, next);
const clickBtn = (page, text) => page.click({ text, selector: "button" });
const postsOf = (pat) => server.find(pat, "POST");
const writePosts = (pat) => postsOf(pat).filter((e) => e.body?.probe !== true);
const acceptedUpgrades = () => server.attach.upgrades.filter((u) => u.accepted);
const waitGone = (page, sel, what, timeout = 8_000) =>
  page.waitFor((s) => document.querySelector(s) === null, { timeout, what }, sel);
const waitHash = (page, want, what, prefix = false) =>
  page.waitFor((w, p) => (p ? location.hash.startsWith(w) : location.hash === w), { what }, want, prefix);
const waitAttr = (page, sel, attr, val, what, timeout = 10_000) =>
  page.waitFor((s, a, v) => document.querySelector(s)?.getAttribute(a) === v, { timeout, what }, sel, attr, val);
const waitNoDialog = (page) => waitGone(page, "aside[role=dialog]", "the drawer closes");
const waitXtermLive = (page, what = "xterm live", timeout = 20_000) =>
  waitAttr(page, "[data-xterm-host]", "data-xterm-live", "1", what, timeout);
const waitXtermGrid = (page, requireLive, what = "xterm 160x32") =>
  page.waitFor((live) => {
    const h = document.querySelector("[data-xterm-host]");
    return h?.getAttribute("data-xterm-cols") === "160" && h?.getAttribute("data-xterm-rows") === "32" && (!live || h?.getAttribute("data-xterm-live") === "1");
  }, { timeout: 20_000, what }, requireLive);
const waitXtermBuffer = (page, needle, what, timeout = 15_000) =>
  page.waitFor((n) => (document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "").includes(n), { timeout, what }, needle);
const openMobileNav = async (page) => {
  await page.click({ label: "打开侧边导航" });
  await page.waitForElement({ label: "侧边导航栏" });
};

function assertFields(obj, expected, where = "") {
  for (const [k, v] of Object.entries(expected)) assert.equal(obj[k], v, `${where} ${k}`.trim());
}

async function assertNoOverflow(page, where) {
  const m = await page.evaluate(() => {
    const inner = [];
    const main = document.querySelector("main") ?? document.body;
    for (const el of [main, ...main.querySelectorAll("*")]) {
      if (el.closest(".overflow-x-auto, .xterm, .agent-observe-host, [data-xterm-host], [data-mindmap-root], [data-spine-scroll-shell], [data-allow-x-scroll], svg")) continue;
      const st = getComputedStyle(el);
      const scrolls = st.overflowX === "auto" || st.overflowX === "scroll" || st.overflowY === "auto" || st.overflowY === "scroll";
      if (!scrolls || el.clientWidth < 120) continue;
      if (el.scrollWidth > el.clientWidth + 2) {
        inner.push({ label: `${el.tagName.toLowerCase()}.${String(el.className ?? "").split(/\s+/).slice(0, 2).join(".")}`, scrollWidth: el.scrollWidth, clientWidth: el.clientWidth });
      }
    }
    const escapes = [];
    for (const card of main.querySelectorAll(".rounded-card")) {
      if (card.closest(".overflow-x-auto, [data-mindmap-root], [data-spine-scroll-shell]")) continue;
      const cr = card.getBoundingClientRect();
      if (cr.width < 120 || cr.height < 20) continue;
      for (const child of card.querySelectorAll("table, aside, section, dl")) {
        if (child.closest(".overflow-x-auto")) continue;
        const r = child.getBoundingClientRect();
        if (r.width > 0 && r.right > cr.right + 2) {
          escapes.push({ label: child.tagName.toLowerCase(), childRight: Math.round(r.right), cardRight: Math.round(cr.right) });
        }
      }
    }
    return { scrollWidth: document.documentElement.scrollWidth, innerWidth: window.innerWidth, inner, escapes };
  });
  assert.ok(noHorizontalOverflow(m), `${where}: page scrolls sideways (${m.scrollWidth} > ${m.innerWidth})`);
  assert.deepEqual(innerHorizontalOverflows(m.inner), [], `${where}: inner horizontal overflow`);
  assert.deepEqual(cardBoundaryEscapes(m.escapes), [], `${where}: element escapes card right edge`);
}

async function assertBannerAlignment(page, where, selector = '[data-testid="upgrade-notice-committed"] [role="status"], [data-testid="home-attention-banner"]') {
  const rows = await page.evaluate((sel) => {
    const out = [];
    for (const el of document.querySelectorAll(sel)) {
      const box = el.getBoundingClientRect();
      if (box.width === 0 || box.height === 0) continue;
      const svg = el.querySelector("svg");
      if (!svg) continue;
      const sr = svg.getBoundingClientRect();
      const textEl =
        [...el.querySelectorAll("span.flex-1, span.min-w-0, p")].find((cand) => {
          const cr = cand.getBoundingClientRect();
          return cr.width > 0 && cr.top < sr.bottom && sr.top < cr.bottom;
        }) ??
        svg.nextElementSibling ??
        el.querySelector("span.flex-1, span.min-w-0, p");
      if (!textEl) continue;
      const tr = textEl.getBoundingClientRect();
      if (sr.width === 0 || tr.width === 0) continue;
      const classes = el.className.split(/\s+/);
      out.push({
        text: (textEl.textContent ?? "").trim().slice(0, 40),
        iconMid: sr.top + sr.height / 2,
        textMid: tr.top + tr.height / 2,
        textHeight: tr.height,
        alignConflict: classes.includes("items-start") && classes.includes("items-center"),
      });
    }
    return out;
  }, selector);
  assert.ok(rows.length > 0, `${where}: expected visible banner matching ${selector}`);
  for (const r of rows) {
    assert.equal(r.alignConflict, false, `${where}: conflicting items-start + items-center on banner (${r.text})`);
    if (r.textHeight <= 28) {
      const diff = Math.abs(r.iconMid - r.textMid);
      assert.ok(diff <= 2.5, `${where}: icon/text vertical drift ${diff.toFixed(1)}px > 2.5px (${r.text})`);
    }
  }
}

async function waitForAttach(predicate, what, timeoutMs = 12_000, intervalMs = 100) {
  const deadline = Date.now() + timeoutMs;
  for (let last; ; await sleep(intervalMs)) {
    last = predicate();
    if (last) return last;
    if (Date.now() > deadline) throw new Error(`J-UI-09: timed out waiting for ${what}; last=${JSON.stringify(last)}`);
  }
}

async function openObserveB(page, ticketCount, where, { checkUpgrades = true } = {}) {
  await page.click(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`);
  await waitXtermGrid(page, true, `${where}: live 160x32`);
  await waitForAttach(() => server.attach.tickets.length === ticketCount, `${where}: ticket #${ticketCount}`, 15_000);
  assert.equal(server.attach.tickets[ticketCount - 1].address, OBSERVE_ADDRESS);
  if (checkUpgrades) {
    await waitForAttach(() => acceptedUpgrades().length === ticketCount, `${where}: upgrade #${ticketCount}`, 10_000);
  }
  await waitXtermBuffer(page, "CJK-中文-MARKER-452", `${where}: B CJK marker`);
  await assertNoOverflow(page, where);
}

function assertStrictTicketPost(post, expectedPath) {
  if (expectedPath) assert.equal(post.path, expectedPath);
  assert.equal(post.search, "", "ticket POST carries no query string");
  assert.match(String(post.headers.accept ?? ""), /application\/json/);
  assert.equal(post.headers["content-type"], "application/json");
  assert.deepEqual(post.body, { mode: "interactive" });
}

function assertSnapshotProbeClear(probe, where) {
  assertFields(probe, { found: true, insideSnapshot: true, inObserveLayer: false }, where);
}

function sampleObserveDomTheme() {
  const oklchToRgb = (l0, c, deg) => {
    const h = (deg * Math.PI) / 180;
    const [a, b] = [c * Math.cos(h), c * Math.sin(h)];
    const [l, m, s] = [(l0 + 0.3963377774 * a + 0.2158037573 * b) ** 3, (l0 - 0.1055613458 * a - 0.0638541728 * b) ** 3, (l0 - 0.0894841775 * a - 1.291485548 * b) ** 3];
    const enc = (v) => { const x = Math.min(1, Math.max(0, v)); return Math.round((x <= 0.0031308 ? 12.92 * x : 1.055 * x ** (1 / 2.4) - 0.055) * 255); };
    return {
      r: enc(4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s),
      g: enc(-1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s),
      b: enc(-0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s),
    };
  };
  const parseRgb = (val) => {
    if (!val) return null;
    const m1 = val.match(/rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+)\s*)?\)/i);
    if (m1) return { r: Math.round(Number(m1[1])), g: Math.round(Number(m1[2])), b: Math.round(Number(m1[3])), a: m1[4] === undefined ? 1 : Number(m1[4]), css: val };
    const m2 = val.match(/oklch\(\s*([\d.]+)(%?)\s+([\d.]+)\s+([\d.]+)(?:\s*\/\s*([\d.]+)(%?))?\s*\)/i);
    if (!m2) return null;
    const l0 = Number(m2[1]) * (m2[2] === "%" ? 0.01 : 1);
    const a = m2[5] === undefined ? 1 : Number(m2[5]) * (m2[6] === "%" ? 0.01 : 1);
    return { ...oklchToRgb(l0, Number(m2[3]), Number(m2[4])), a, css: val };
  };
  const lum = (c) => (c ? 0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b : null);
  const host = document.querySelector(".agent-observe-host");
  if (!host) return { found: false };
  const xterm = host.querySelector(".xterm");
  const spans = [...host.querySelectorAll(".xterm-rows span")]
    .map((sp) => ({ text: (sp.textContent ?? "").replace(/\s+/g, " ").trim().slice(0, 48), cls: sp.className, color: getComputedStyle(sp).color, rgb: parseRgb(getComputedStyle(sp).color) }))
    .filter((sp) => sp.text.length > 0);
  const classIs = (cls, slot) => new RegExp(`(?:^|\\s)xterm-fg-${slot}(?:\\s|$)`).test(cls);
  const pick = (xs) => { const s = xs.find((sp) => sp.rgb && sp.rgb.a > 0.5); return s ? { css: s.color, rgb: s.rgb, text: s.text, cls: s.cls } : null; };
  const colored = spans.filter((s) => s.rgb && s.rgb.a > 0.5 && Math.max(s.rgb.r, s.rgb.g, s.rgb.b) - Math.min(s.rgb.r, s.rgb.g, s.rgb.b) > 24);
  const hostBg = parseRgb(getComputedStyle(host).backgroundColor);
  return {
    found: Boolean(xterm && spans.length > 0), renderer: xterm?.className ?? null, canvasCount: host.querySelectorAll("canvas").length,
    hostBg, hostLum: lum(hostBg), green: pick(spans.filter((s) => classIs(s.cls, 2))), cyan: pick(spans.filter((s) => classIs(s.cls, 6))),
    defaultFg: pick(spans.filter((s) => !/xterm-fg-\d+/.test(s.cls) && /[一-鿿]/.test(s.text))), coloredCount: colored.length,
  };
}

function assertObserveDarkPalette(sample, where) {
  assert.ok(sample.found, `xterm DOM sampled (${where}): ${JSON.stringify(sample)}`);
  assert.match(sample.renderer ?? "", /xterm-dom-renderer-owner/);
  assert.equal(sample.canvasCount, 0);
  assert.ok(sample.hostBg && sample.hostBg.a > 0.9 && sample.hostLum !== null && sample.hostLum < 60, `${where}: hostBg`);
  assert.ok(sample.green && sample.green.rgb.g > 150 && sample.green.rgb.g - sample.green.rgb.r > 15 && sample.green.rgb.g - sample.green.rgb.b > 5, `${where}: green`);
  assert.ok(sample.cyan && sample.cyan.rgb.g > 150 && sample.cyan.rgb.b > 150 && Math.min(sample.cyan.rgb.g, sample.cyan.rgb.b) - sample.cyan.rgb.r > 20, `${where}: cyan`);
  assert.ok(sample.defaultFg && sample.defaultFg.rgb.r > 170 && sample.defaultFg.rgb.g > 170 && sample.defaultFg.rgb.b > 170, `${where}: defaultFg`);
  assert.ok(sample.coloredCount >= 2, `${where}: coloredCount=${sample.coloredCount}`);
}

async function applyObserveTheme(theme) {
  try { window.localStorage.setItem("spawn.theme", theme); } catch { /* ignore */ }
  window.dispatchEvent(new Event("spawn:theme-change"));
  await new Promise((r) => setTimeout(r, 150));
  return document.documentElement.dataset.theme ?? null;
}

function sampleWidthGeometry() {
  const host = document.querySelector("[data-xterm-host]");
  const actions =
    document.querySelector("[data-screen-toolbar-actions]") ??
    host?.closest("[data-theme='dark']")?.querySelector("header") ??
    null;
  const section =
    actions?.closest("section") ??
    host?.closest("[data-theme='dark']") ??
    document.querySelector("section[aria-label='终端实时屏幕']");
  if (!host || !actions) return { found: false };
  const cs = getComputedStyle(host);
  const box = (el) => (el ? el.getBoundingClientRect().toJSON() : null);
  const actionChildren = [...actions.children].map((el) => {
    const r = el.getBoundingClientRect();
    const s = getComputedStyle(el);
    return { box: box(el), visible: r.width > 0 && r.height > 0 && s.visibility !== "hidden" && s.display !== "none" };
  });
  return {
    found: true, font: host.getAttribute("data-xterm-font-size"), cols: host.getAttribute("data-xterm-cols"),
    rows: host.getAttribute("data-xterm-rows"), live: host.getAttribute("data-xterm-live"),
    overflowX: cs.overflowX, overflowY: cs.overflowY, minWidth: cs.minWidth, maxWidth: cs.maxWidth,
    sectionRect: box(section), actionsRect: box(actions), actionsClass: actions.className, actionChildren,
  };
}

function probeSnapshotMarker(marker) {
  const snap = document.querySelector("[data-screen-snapshot]");
  if (!snap) return { found: false, reason: "no snapshot group" };
  const target = [...snap.querySelectorAll("pre, div, span")].filter((el) => (el.textContent ?? "").includes(marker)).at(-1) ?? null;
  if (!target) return { found: false, reason: "marker element not found" };
  target.scrollIntoView({ block: "center", inline: "nearest" });
  const r = target.getBoundingClientRect();
  const top = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
  return {
    found: true, topTag: top ? top.tagName.toLowerCase() : null,
    insideSnapshot: top ? snap.contains(top) : false, inObserveLayer: Boolean(top?.closest?.(".agent-observe-layer")),
  };
}

function probeLiveDropCoverage() {
  const host = document.querySelector("[data-xterm-host]");
  const layer = document.querySelector(".agent-observe-layer");
  const snap = document.querySelector("[data-screen-snapshot]");
  if (!host) return { found: false };
  const r = host.getBoundingClientRect();
  const top = document.elementFromPoint(r.x + r.width / 2, r.y + r.height / 2);
  const hs = getComputedStyle(host);
  return {
    live: host.getAttribute("data-xterm-live"), hostVisibility: hs.visibility, hostPointerEvents: hs.pointerEvents,
    layerPointerEvents: layer ? getComputedStyle(layer).pointerEvents : null,
    topInSnapshot: Boolean(top && snap?.contains(top)), topInPre: Boolean(top?.closest?.("pre")),
    topInObserveLayer: Boolean(top?.closest?.(".agent-observe-layer")), topIsHostOrDescendant: Boolean(top?.closest?.("[data-xterm-host]")),
  };
}

function assertWidthGeometry(geo, where, { mode, mobile }) {
  assertFields(geo, { found: true, cols: "160", rows: "32", live: "1", overflowX: "auto", overflowY: "auto", minWidth: "0px", maxWidth: "100%" }, where);
  assert.ok(geo.sectionRect && geo.actionsRect && inside(geo.actionsRect, geo.sectionRect, 1));
  for (const child of geo.actionChildren) {
    if (child.visible && child.box) assert.ok(inside(child.box, geo.actionsRect, 1), `${where}: child inside actions box`);
  }
  const font = Number(geo.font);
  assert.ok(Number.isFinite(font));
  if (mode === "one-to-one") assert.equal(geo.font, "12");
  else {
    assert.ok(font >= 9.5 && font <= 12 && Number.isInteger(font * 2), `${where}: fit font ${geo.font}`);
    if (mobile) assert.equal(geo.font, "9.5");
  }
}

async function runJUi09ObserveHappy(page, mobile) {
  await waitXtermGrid(page, false, "xterm ready grid 160x32");
  await waitXtermBuffer(page, "CJK-中文-MARKER-452", "first CJK marker", 10_000);
  const firstBuf = await page.evaluate(() => document.querySelector("[data-xterm-host]")?.getAttribute("data-xterm-buffer") ?? "");
  assert.ok(firstBuf.includes("ANSI-MARKER-452"), `ANSI marker painted: ${firstBuf}`);
  await sleep(650);
  const stable = await page.evaluate(() => {
    const h = document.querySelector("[data-xterm-host]");
    return { cols: h?.getAttribute("data-xterm-cols"), rows: h?.getAttribute("data-xterm-rows"), buffer: h?.getAttribute("data-xterm-buffer") ?? "" };
  });
  assertFields(stable, { cols: "160", rows: "32" });
  assert.ok(stable.buffer.includes("CJK-中文-MARKER-452") && stable.buffer.includes("ANSI-MARKER-452"));

  await page.frames(2);
  await waitForAttach(() => server.attach.frames.length >= 1, "first ack frame", 10_000);
  for (const frame of server.attach.frames) assert.match(frame.text, /^\{"type":"ack","bytes":[1-9][0-9]*\}$/);
  assert.ok(server.attach.sessions[0]?.acks.length >= 1);
  assert.deepEqual(server.attach.violations, []);
  assert.ok(server.attach.upgrades.every((u) => u.accepted && u.protocol === "spawn-terminal.v1"));

  const ticketPosts = postsOf(/\/attach-ticket$/);
  assert.equal(ticketPosts.length, 1);
  assertStrictTicketPost(ticketPosts[0]);
  assert.equal(server.attach.tickets.length, 1);
  const firstTicket = server.attach.tickets[0];
  assert.equal(firstTicket.address, OBSERVE_ADDRESS);
  assert.match(firstTicket.ticket, /^[A-Za-z0-9_-]{16,}$/);
  assert.deepEqual(server.attach.upgrades[0].offered, ["spawn-terminal.v1", `spawn-attach-ticket-${firstTicket.ticket}`]);
  assert.equal(server.attach.upgrades[0].path, `/api/agents/${OBSERVE_ADDRESS}/attach`);

  assert.equal(server.attach.drainOldestSession(), 1);
  await waitAttr(page, "[data-xterm-host]", "data-xterm-live", "0", "data-xterm-live=0 on 1012", 5_000);
  assertFields(await page.evaluate(probeLiveDropCoverage), {
    live: "0", hostVisibility: "hidden", hostPointerEvents: "none", layerPointerEvents: "none",
    topInSnapshot: true, topInPre: true, topInObserveLayer: false, topIsHostOrDescendant: false,
  }, "1012 drop");

  await waitForAttach(() => server.attach.tickets.length >= 2, "reconnect ticket", 15_000);
  assert.equal(server.attach.tickets[1].address, OBSERVE_ADDRESS);
  assert.notEqual(server.attach.tickets[0].ticket, server.attach.tickets[1].ticket);
  await waitXtermBuffer(page, "RECONNECT-SECOND-TICKET-OK", "second-ticket reconnect marker");
  await waitForAttach(() => (server.attach.sessions[1]?.acks.length ?? 0) >= 1, "session 2 ack", 10_000);
  for (const s of server.attach.sessions) for (const ack of s.acks) assert.ok(Number.isInteger(ack.bytes) && ack.bytes >= 1);
  assert.deepEqual(server.attach.violations, []);
  assert.equal(acceptedUpgrades().length, 2);
  await waitXtermLive(page, "data-xterm-live returns to 1", 15_000);

  assert.equal(server.attach.drainOldestSession(1000, "fixture: terminal exited"), 2);
  await page.waitFor(() => {
    const s = document.querySelector("[data-attach-fallback]");
    return s?.getAttribute("data-attach-state") === "fallback" && s?.getAttribute("data-attach-reason") === "terminal_exited";
  }, { timeout: 10_000, what: "terminal_exited fallback strip" });
  await page.waitFor(() => document.querySelector(".agent-observe-layer") === null && document.querySelector("[data-xterm-host]") === null, { timeout: 8_000, what: "layer/host unmount" });
  assertSnapshotProbeClear(await page.evaluate(probeSnapshotMarker, OBSERVE_UNDERLAY_MARKER), "terminal-exit unmount");
  assert.deepEqual(
    await page.evaluate(() => { const b = document.querySelector("[data-attach-fallback-retry]"); return { exists: Boolean(b), disabled: b?.disabled ?? null }; }),
    { exists: true, disabled: false },
  );
  await page.click("[data-attach-fallback-retry]");
  await waitXtermLive(page, "Retry remount live");
  await waitForAttach(() => server.attach.tickets.length >= 3, "Retry ticket #3", 15_000);
  assert.equal(server.attach.tickets[2].address, OBSERVE_ADDRESS);
  assert.equal(acceptedUpgrades().length, 3);
  await waitXtermBuffer(page, "CJK-中文-MARKER-452", "CJK marker after Retry");
  await assertNoOverflow(page, "J-UI-09 terminal-exit fallback + Retry");

  await page.frames(8);
  await sleep(450);
  const darkSample = await page.evaluate(sampleObserveDomTheme);
  assertObserveDarkPalette(darkSample, "initial page theme");

  for (const [theme, waitMs, checkBg] of [["light", 400, true], ["dark", 200, false]]) {
    assert.equal(await page.evaluate(applyObserveTheme, theme), theme);
    await page.waitFor((t) => document.documentElement.dataset.theme === t, { timeout: 5_000, what: `${theme} theme` }, theme);
    await sleep(waitMs);
    const sample = await page.evaluate(sampleObserveDomTheme);
    assertObserveDarkPalette(sample, `${theme} page theme`);
    if (checkBg) assert.equal(sample.hostBg.css, darkSample.hostBg.css);
    for (const slot of checkBg ? ["green", "cyan", "defaultFg"] : ["green", "cyan"]) {
      assert.equal(sample[slot]?.css ?? null, darkSample[slot]?.css ?? null);
    }
  }

  const chromeState = await page.evaluate(() => ({
    modeButtons: document.querySelectorAll("[data-observe-mode]").length,
    snapshotFallback: document.querySelector("[data-attach-fallback-snapshot]") !== null,
    badgeText: document.querySelector(".agent-observe-badge")?.textContent?.trim() ?? "",
    oneToOne: document.querySelector('[data-radio-value="one-to-one"]'),
    fit: document.querySelector('[data-radio-value="fit"]'),
    directToggle: document.querySelector("[data-direct-kbd-toggle]"),
    directHint: document.querySelector("[data-direct-kbd-snapshot-hint]"),
  }));
  assertFields(chromeState, { modeButtons: 0, snapshotFallback: false, oneToOne: null, fit: null, directToggle: null, directHint: null }, "chrome");
  assert.ok(chromeState.badgeText.includes("实时"));
  assertWidthGeometry(await page.evaluate(sampleWidthGeometry), "J-UI-09 default fit", { mode: "fit", mobile });
  await assertNoOverflow(page, "J-UI-09 simplified chrome");
  await page.evaluate(applyObserveTheme, "system");
}

async function runJUi09ObserveForbidden(page) {
  await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
  await page.waitFor(() => {
    const s = document.querySelector("[data-attach-fallback]");
    return s?.getAttribute("data-attach-notice") === "fallback" && s?.getAttribute("data-attach-reason") === "ticket_forbidden" &&
      document.querySelector("[data-observe-layer]") === null && document.querySelector("[data-xterm-host]") === null;
  }, { timeout: 10_000, what: "ticket_forbidden strip + unmounted layer/host" });
  assert.match(await page.evaluate(() => document.querySelector("[data-attach-fallback]")?.className ?? ""), /agent-observe-notice/);
  assert.ok((await bodyText(page)).includes("403"));
  assert.deepEqual(
    await page.evaluate(() => ({ toolbar: document.querySelector("[data-attach-retry]") ?? null, stripRetry: document.querySelector("[data-attach-fallback-retry]") ?? null })),
    { toolbar: null, stripRetry: null },
  );

  await waitForAttach(() => postsOf(/\/attach-ticket$/).length >= 1, "forbidden ticket POST", 10_000);
  const posts = postsOf(/\/attach-ticket$/);
  assert.equal(posts.length, 1);
  assertStrictTicketPost(posts[0], `/api/agents/${OBSERVE_EXT_ADDRESS}/attach-ticket`);
  assert.equal(server.attach.tickets.length + server.attach.upgrades.length, 0);
  assert.deepEqual(server.attach.violations, []);

  await page.waitForText(OBSERVE_UNDERLAY_MARKER, { timeout: 8_000 });
  const probe = await page.evaluate(probeSnapshotMarker, OBSERVE_UNDERLAY_MARKER);
  assertSnapshotProbeClear(probe, "J-UI-09b 403");
  assert.ok(probe.topTag);

  const snapReqs = () => server.find(new RegExp(`/api/agents/${OBSERVE_EXT_ADDRESS}/snapshot$`), "GET");
  await waitForAttach(() => snapReqs().length >= 4, "four 2s snapshot cadence samples", 12_000);
  const snaps = snapReqs().map((e) => e.at).sort((a, b) => a - b);
  for (let i = 1; i < snaps.length; i += 1) {
    const gap = snaps[i] - snaps[i - 1];
    assert.ok(gap >= 1_500 && gap <= 3_200, `snapshot poll gap ${gap}ms`);
  }
  await assertNoOverflow(page, "J-UI-09b 403 fallback");
}

async function runJUi09SwitchScope(page, mobile) {
  await page.waitForElement("[data-attach-fallback]", { timeout: 20_000 });
  await waitAttr(page, "[data-attach-fallback]", "data-attach-reason", "ticket_forbidden", "A ticket_forbidden");
  await page.waitForText(OBSERVE_EXT_UNDERLAY_MARKER, { timeout: 8_000 });
  assertSnapshotProbeClear(await page.evaluate(probeSnapshotMarker, OBSERVE_EXT_UNDERLAY_MARKER), "J-UI-09c A");
  const aPosts = postsOf(/\/attach-ticket$/);
  assert.equal(aPosts.length, 1);
  assert.equal(aPosts[0].path, `/api/agents/${OBSERVE_EXT_ADDRESS}/attach-ticket`);
  assert.equal(server.attach.tickets.length + server.attach.upgrades.length, 0);
  await assertNoOverflow(page, "J-UI-09c A fallback");

  await page.click("[data-mobile-back]");
  await page.waitForElement(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`, { timeout: 8_000 });
  await page.frames(2);
  await openObserveB(page, 1, "J-UI-09c B live");
  await waitGone(page, "[data-attach-fallback]", "A fallback clears");
  assertFields(acceptedUpgrades()[0], { address: OBSERVE_ADDRESS, path: `/api/agents/${OBSERVE_ADDRESS}/attach` });
  assert.equal(postsOf(/\/attach-ticket$/).length, 2);
  assert.deepEqual(server.attach.violations, []);
  assert.ok(!(await bodyText(page)).includes(OBSERVE_EXT_UNDERLAY_MARKER));
}

async function runJUi09MobileVisibility(page, mobile) {
  const tag = mobile ? "mobile" : "desktop";
  await page.waitForElement(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`, { timeout: 15_000 });
  await page.frames(2);
  await sleep(1_200);
  assert.equal(postsOf(/\/attach-ticket$/).length + server.attach.upgrades.length, 0);
  assert.equal(await page.evaluate(() => document.querySelector("[data-xterm-host]") === null), true);
  await assertNoOverflow(page, `J-UI-09d ${tag} bare overview`);

  await openObserveB(page, 1, `J-UI-09d ${tag} B live`);
  await page.click("[data-mobile-back]");
  await waitGone(page, "[data-xterm-host]", "Back unmounts");
  await waitForAttach(() => server.attach.sessions.some((s) => s.clientCloseCode === 1000), "Back closes 1000", 10_000);
  await page.waitForElement(`[data-agent-row-address="${OBSERVE_ADDRESS}"]`, { timeout: 8_000 });
  await assertNoOverflow(page, `J-UI-09d ${tag} Back overview`);
  await openObserveB(page, 2, `J-UI-09d ${tag} re-tap B`);
}

function drawerHeader(page) {
  return page.evaluate(() => {
    const dialog = [...document.querySelectorAll("aside[role=dialog]")].at(-1);
    if (!dialog) return null;
    const header = dialog.querySelector("header");
    const box = (el) => (el ? el.getBoundingClientRect().toJSON() : null);
    const shown = (el) => el && getComputedStyle(el).display !== "none" && el.getBoundingClientRect().width > 0;
    const close = header.querySelector("button[data-drawer-close]");
    const kbd = header.querySelector("kbd");
    const extra = [...header.querySelectorAll("button")].filter((el) => el !== close && shown(el) && el.innerText.trim() !== "");
    return {
      dialog: box(dialog), title: header.querySelector("h2")?.innerText ?? null,
      close: box(close), kbd: shown(kbd) ? box(kbd) : null,
      actions: extra.map((el) => ({ text: el.innerText.trim(), box: box(el) })),
    };
  });
}

async function assertHomeIsTheAnswer(page, where) {
  await page.waitForElement('[data-testid="supervisor-card"]');
  const home = normalizeHome(await page.evaluate(async () => (await fetch("/api/home")).json()));
  const seen = await page.evaluate(() => {
    const text = (s) => document.querySelector(s)?.innerText ?? null;
    return {
      tone: text('[data-testid="system-tone"]'),
      reasons: [...document.querySelectorAll('[data-testid="system-reasons"] li')].map((li) => li.innerText.trim()),
      nodes: text('[data-testid="tile-nodes"]'), alwaysOn: text('[data-testid="tile-always-on"]'), agents: text('[data-testid="tile-agents"]'),
      supervisor: document.querySelector('[data-testid="supervisor-card"]')?.getAttribute("data-state") ?? null,
      supervisorText: text('[data-testid="supervisor-card"]'),
      badges: [...document.querySelectorAll('[data-testid="home-act-count"]')].map((el) => el.innerText.trim()),
      hasAttentionBanner: document.querySelector('[data-testid="home-attention-banner"]') !== null,
      body: document.body.innerText,
    };
  });
  const tone = {
    healthy: "运行正常",
    recovering: "自动处置中",
    attention: "需要关注",
    degraded: "系统降级",
  }[home.system_status.tone];
  assert.ok(seen.tone?.includes(tone), `${where}: tone ${seen.tone} != ${tone}`);
  assert.deepEqual(
    seen.reasons,
    home.system_status.reasons
      .filter((r) => !(seen.hasAttentionBanner && r.kind === "human_action_needed"))
      .map((r) => reasonWords(r, "zh").text),
  );
  const nodes = clusterWords(home.cluster.topology, "zh");
  assert.ok(seen.nodes?.includes(nodes.figure) && seen.nodes.includes(nodes.line));
  if (home.cluster.topology.kind === "cluster") assert.ok(!seen.body.includes("单机控制面"));
  assert.equal(seen.supervisor, home.supervisor.state.kind);
  assert.ok(seen.supervisorText?.includes(supervisorBadge(home.supervisor.state, "zh").label));
  assert.ok(seen.alwaysOn?.includes(`${home.always_on.running}/${home.always_on.expected}`));
  assert.ok(seen.agents?.includes(String(home.agents.running)));
  assert.equal(seen.hasAttentionBanner, home.action_required.act_count > 0);
  for (const badge of seen.badges) assert.equal(badge, String(home.action_required.act_count));
  assert.ok(!/undefined|NaN|\[object Object\]/.test(seen.body));
  return home;
}

function assertHeaderRow(header, where) {
  assert.ok(header, `${where}: no drawer open`);
  const controls = [...header.actions.map((a) => a.box), ...(header.kbd ? [header.kbd] : []), header.close];
  assert.ok(alignedRow(controls, 3) && noneOverlap(controls), `${where}: header controls layout`);
  for (const c of controls) assert.ok(inside(c, header.dialog), `${where}: control leaves drawer`);
}

for (const viewport of [VIEWPORTS.desktop, VIEWPORTS.mobile]) {
  const mobile = viewport.mobile;
  describe(`${viewport.name} ${viewport.width}×${viewport.height}`, { skip: chrome ? false : "no Chrome or Chromium on this host" }, () => {
    test("J-UI-01 Action Inbox: Home stays clean with entry strip, Inbox shows real screen & Jev context, reply/approve/read-only work", async () => {
      await journey("J-UI-01-remote-operator", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForElement('[data-testid="home-attention-banner"]');
        await page.waitForElement('[data-testid="upgrade-notice-committed"]');
        const home = await assertHomeIsTheAnswer(page, "Home");
        assert.equal(home.cluster.topology.kind, "cluster");
        assert.equal(home.supervisor.state.kind, "needs_human");
        assert.equal(await page.exists('form[data-quick-reply="true"]'), false, "Home has no inline quick-reply box");
        await assertBannerAlignment(page, "Home upgrade + attention banners");
        await assertNoOverflow(page, "Home");

        await page.click('[data-testid="home-open-inbox"]');
        await waitHash(page, "#/inbox", "inbox route", true);
        await page.waitForElement('[data-testid="inbox-screen-context"]');
        const reply = 'form[data-quick-reply="true"] textarea';
        await page.waitFor((s) => { const el = document.querySelector(s); return el !== null && !el.disabled; }, { what: "reply box enabled" }, reply);
        const text = await bodyText(page);
        assert.ok(
          text.includes("HUMAN: Open the PR against main now") &&
          text.includes("It asks its owner whether to open the PR now") &&
          !text.includes("WAITING_FOR_USER_INPUT"),
        );
        const probes = postsOf(new RegExp(`^/api/approvals/${SUPERVISOR}/act$`));
        assert.ok(probes.length >= 1 && probes.every((e) => e.body?.probe === true));
        await assertNoOverflow(page, "Inbox");

        await clickBtn(page, "打开 Agent");
        await page.waitForElement('aside[role=dialog] [data-agent-reply="true"] textarea');
        await waitHash(page, "#/fleet/session_supervisor", "agent route");
        await page.waitFor(() => document.activeElement?.tagName === "TEXTAREA", { what: "reply focus" });
        await page.frames(3);
        assert.ok(aboveFold(await page.rect('aside[role=dialog] [data-agent-reply="true"] textarea'), viewport));
        assert.ok((await bodyText(page)).includes("需要你处理"));
        await page.press("Escape");
        await waitNoDialog(page);

        await page.click('[data-testid="home-open-inbox"]');
        await waitHash(page, "#/inbox", "back to inbox", true);
        await page.waitFor((s) => { const el = document.querySelector(s); return el !== null && !el.disabled; }, { what: "reply box re-enabled" }, reply);
        server.clear();
        await page.click(reply);
        await page.type("Open the PR now; the deploy can follow.");
        await page.press("Enter");
        await page.waitForText("已发送，等待 Agent 读到");
        assert.ok(await page.exists('[data-action-sent="true"]'));
        const writes = writePosts(new RegExp(`^/api/approvals/${SUPERVISOR}/act$`));
        assert.equal(writes.length, 1);
        assertFields(writes[0].body, { action: "text", text: "Open the PR now; the deploy can follow." });
        assert.match(writes[0].body.key, /\S{8,}/);
        assert.equal(writes[0].headers["idempotency-key"], writes[0].body.key);
        await assertNoOverflow(page, "Inbox after reply");
      }, { prepare: (s) => { s.upgradeCommitted = true; } });

      await journey("J-UI-01-remote-readonly", viewport, "remote-readonly", "#/fleet", async (page) => {
        await page.waitForElement('[data-testid="home-attention-banner"]');
        const home = await assertHomeIsTheAnswer(page, "Home (read-only, n199 lost)");
        assert.equal(home.system_status.tone, "degraded");
        assert.ok(home.system_status.reasons.some((r) => r.kind === "node_offline" && r.nodes.includes("n199")));
        await page.click('[data-testid="home-open-inbox"]');
        await waitHash(page, "#/inbox", "inbox route (read-only)", true);
        await page.waitForElement('[data-testid="inbox-action-dock"]');
        await page.waitForText("只读访问");
        assert.equal(await page.exists('form[data-quick-reply="true"]'), false);
        const text = await bodyText(page);
        assert.ok(!text.includes("请打开 Agent 回复") && !text.includes("WAITING_FOR_USER_INPUT"));
        assert.deepEqual(postsOf(/^\/api\/(approvals|sessions)\//), []);
        await assertNoOverflow(page, "Inbox (read-only)");
      }, { prepare: (s) => { s.n199Lost = true; } });

      await journey("J-UI-01-local-operator", viewport, "local-operator", "#/inbox", async (page) => {
        await page.waitForElement('[data-action-key="approval:session_worker_local:51aa09c3e7d2b6f8"]');
        await page.click('[data-action-key="approval:session_worker_local:51aa09c3e7d2b6f8"] button');
        await page.waitForText("Allow once");
        await page.waitFor(() => [...document.querySelectorAll("button")].some((b) => b.innerText.includes("Allow once") && !b.disabled), { what: "Allow once enabled" });
        assert.ok(await page.exists({ text: "Deny", selector: "button[data-choice-index]", exact: false }));
        server.clear();
        await page.click({ text: "Allow once", selector: "button[data-choice-index]", exact: false });
        await page.waitForText("已发送：Allow once");
        const writes = writePosts(/\/act$/);
        assert.equal(writes.length, 1);
        assertFields(writes[0].body, { action: "allow", choice_id: "allow" });
        assert.match(writes[0].body.approval_id, /^session_worker_local:/);
        assert.equal(writes[0].headers["idempotency-key"], writes[0].body.key);
        await assertNoOverflow(page, "Inbox (local)");
      });
    });

    test("J-UI-02 Agent drawer: one header row, a remote screen without an error box or a 3 s pane poll", async () => {
      await journey("J-UI-02-supervisor", viewport, "remote-operator", `#/fleet/${SUPERVISOR}`, async (page) => {
        await page.waitForElement("aside[role=dialog] header button[data-drawer-close]");
        await page.waitForText(mobile ? "时间线" : "会话时间线");
        await page.frames(3);
        const header = await drawerHeader(page);
        assert.equal(header.actions.length, 1);
        assert.equal(header.actions[0].text.replace(/\s+/g, ""), mobile ? "时间线" : "会话时间线");
        assertHeaderRow(header, "agent drawer");
        if (!mobile) assert.ok(header.kbd);
        await page.waitForText("判断时截取");
        const text = await bodyText(page);
        assert.ok(!text.includes("这次没能读到它的屏幕") && text.includes("HUMAN: Open the PR against main now"));
        await assertNoOverflow(page, "agent drawer");
      });

      await journey("J-UI-02-worker", viewport, "remote-operator", `#/fleet/${WORKER}`, async (page) => {
        const note = "远端算力节点运行中";
        await page.waitForText(note);
        const opened = Date.now();
        const panel = await page.evaluate((w) => {
          const el = [...document.querySelectorAll("aside[role=dialog] section")].find((s) => s.innerText.includes(w));
          return el ? el.getBoundingClientRect().toJSON() : null;
        }, note);
        assert.ok(panel && panel.height <= 160);
        assertHeaderRow(await drawerHeader(page), "worker drawer");
        await sleep(7_000);
        assert.ok(server.find(new RegExp(`^/api/sessions/${WORKER}/pane$`)).filter((e) => e.at >= opened - 2_000).length <= 2);
        await assertNoOverflow(page, "worker drawer");
      });
    });

    test("J-UI-03 Dense mind map is default entry, keeps full-bleed canvas, expands vertically on portrait, and filters intent live", async () => {
      await journey("J-UI-03-overview", viewport, "remote-operator", "#/features", async (page) => {
        await page.waitForElement("[data-mindmap-node]");
        await page.frames(6);
        assert.equal(
          await page.evaluate(() =>
            [...document.querySelectorAll("button[aria-pressed=true]")].some((b) => b.innerText.trim() === "导图"),
          ),
          true,
        );
        const canvas = await page.rect("[data-mindmap-canvas]");
        const cards = await page.evaluate(() => [...document.querySelectorAll("[data-mindmap-node]")].map((el) => el.getBoundingClientRect().toJSON()));
        assert.equal(cards.length, 11);
        assert.ok(canvas.height > viewport.height * 0.7 && canvas.bottom <= viewport.height);
        assert.ok(cards.every((c) => inside(c, canvas) && c.width >= viewport.width * (mobile ? 0.4 : 0.18)));
        assert.equal(await page.exists("[data-root-intent]"), false);
        const branch = '[data-mindmap-node] button[aria-label*="Branch 0"]';
        await page.click(branch);
        await page.waitFor(() => document.querySelectorAll("[data-mindmap-node]").length > 11);
        await page.frames(6);
        await assertNoOverflow(page, "dense mind map expanded");
        await page.click(branch);
        await page.frames(6);
        assert.equal(await page.evaluate(() => document.querySelectorAll("[data-mindmap-node]").length), 11);
        await page.click("[data-mindmap-details]");
        await page.waitForElement("[data-root-intent]");
        await page.waitForText("187 个目标尚未映射");
        await page.press("Escape");
        await page.frames(3);
        assert.deepEqual(await page.rect("[data-mindmap-canvas]"), canvas);
        await page.click("[data-mindmap-details]");
        await page.click("[data-root-intent-clause]");
        await page.waitForElement("[data-mindmap-overlay-drawer]");
        await page.waitForElement("[data-mindmap-intent-chip]");
        assert.equal(await page.exists("[data-root-intent]"), false);
        await page.click('[data-mindmap-intent-chip] button');
        await page.frames(3);
        assert.equal(await page.exists("[data-mindmap-intent-chip]"), false);
      }, { prepare: (s) => { s.denseMap = true; s.blocker = false; } });
    });

    test("J-UI-03 Feature mind map: a deep child keeps the canvas, the scroll and its place; links only on focus", async () => {
      await journey("J-UI-03", viewport, "remote-operator", "#/features", async (page) => {
        await page.click({ text: "导图", selector: "button" });
        await page.waitForElement('[data-mindmap-node="true"]');
        await page.frames(4);
        await sleep(300);
        const arcsSel = "[data-mindmap-canvas=true] svg > g:nth-of-type(2) > g";
        const arcs = () => page.evaluate((s) => document.querySelectorAll(s).length, arcsSel);
        const waitArcs = (min, exact, what) => page.waitFor((s, m, e) => (e ? document.querySelectorAll(s).length === m : document.querySelectorAll(s).length >= m), { what }, arcsSel, min, exact);
        assert.equal(await arcs(), 0);
        const node = (title) => page.evaluate((w) => {
          const el = [...document.querySelectorAll('[data-mindmap-node="true"]')].find((c) => c.innerText.includes(w));
          return el ? el.getBoundingClientRect().toJSON() : null;
        }, title);
        if (!mobile) {
          await page.hover({ text: "机群看板与 Agent 详情", selector: '[data-mindmap-node="true"]', exact: false });
          await waitArcs(1, false, "hover links");
          await page.mouseTo(viewport.width - 4, viewport.height - 4);
          await waitArcs(0, true, "links clear");
        }
        await page.click('[data-mindmap-all-links="true"]');
        await waitArcs(8, false, "all links");
        await page.click('[data-mindmap-all-links="true"]');
        await waitArcs(0, true, "links hidden");

        const canvas = await page.rect('[data-mindmap-canvas="true"]');
        let child = await node(DEEP_CHILD_TITLE);
        assert.ok(child);
        if (!inside(child, canvas, -8)) {
          const from = { x: canvas.x + canvas.width * 0.8, y: canvas.y + 40 };
          const dx = child.x + child.width - (canvas.x + canvas.width) + 48;
          await page.drag(from, { x: from.x - dx, y: from.y });
          await page.frames(3);
          child = await node(DEEP_CHILD_TITLE);
          assert.ok(inside(child, canvas, -8));
        }
        const readScroll = () => page.evaluate(() => ({ window: window.scrollY, shell: document.querySelector("[data-mindmap-shell=true]")?.scrollTop ?? 0 }));
        const scrollBefore = await readScroll();
        await page.evaluate((w) => {
          [...document.querySelectorAll('[data-mindmap-node="true"]')].find((el) => el.innerText.includes(w)).querySelector("button").setAttribute("data-e2e-target", "deep-child");
        }, DEEP_CHILD_TITLE);
        await page.click('[data-e2e-target="deep-child"]');
        await page.waitForElement('[data-mindmap-overlay-drawer="true"]');
        await page.frames(4);
        await sleep(400);
        const [canvasAfter, overlay, childAfter, scrollAfter] = await Promise.all([
          page.rect('[data-mindmap-canvas="true"]'), page.rect('[data-mindmap-overlay-drawer="true"]'), node(DEEP_CHILD_TITLE), readScroll(),
        ]);
        assert.ok(Math.abs(canvasAfter.width - canvas.width) < 1 && Math.abs(canvasAfter.height - canvas.height) < 1);
        assert.deepEqual(scrollAfter, scrollBefore);
        assert.ok(inside(childAfter, unobstructed(canvasAfter, overlay)) && (await arcs()) > 0);
        assert.ok(await page.evaluate((w) => document.querySelector('[data-mindmap-overlay-drawer="true"]').innerText.includes(w), DEEP_CHILD_TITLE));
        await assertNoOverflow(page, "mind map");
      });
    });

    test("J-UI-04 Hardware: cached switches paint at once, n252's memory is real, n199 warming renders", async () => {
      await journey("J-UI-04", viewport, "remote-operator", "#/hardware", async (page) => {
        await waitAttr(page, "main [aria-busy]", "aria-busy", "false", "hardware loaded");
        await page.waitForElement("[role=group] button[aria-pressed]");
        const card = (name) => page.evaluate((w) => [...document.querySelectorAll('main [aria-busy="false"] section button[aria-pressed]')].find((b) => b.querySelector("span")?.innerText === w)?.innerText ?? null, name);
        const n252 = await page.waitFor(
          () => [...document.querySelectorAll('main [aria-busy="false"] section button[aria-pressed]')].find((b) => b.querySelector("span")?.innerText === "n252")?.innerText,
          { what: "n252 card" },
        );
        assert.match(n252, /211G \/ 512G · 可用 301G · 41\.2%/);
        const n199 = await card("n199");
        assert.ok(n199 && !/NaN|undefined|Infinity/.test(n199) && !/NaN|Infinity/.test(await bodyText(page)));
        const scope = (label) => page.click({ text: label, selector: "[role=group] button" });
        const painted = async (want, what) => {
          await page.frames(2);
          const s = await page.evaluate(() => ({
            busy: document.querySelector("[aria-busy]")?.getAttribute("aria-busy"),
            loading: document.body.innerText.includes("正在加载…"),
            shown: document.querySelector("[aria-busy] header .ml-auto")?.innerText ?? "",
          }));
          assertFields(s, { loading: false, busy: "false" }, what);
          assert.ok(s.shown.includes(want), `${what}: ${s.shown}`);
        };
        const scopes = ["n252", "mac24", "n199", "全部节点"];
        for (const name of scopes) { await scope(name); await waitAttr(page, "[aria-busy]", "aria-busy", "false", `scope ${name}`); await sleep(700); }
        for (const name of scopes) {
          await scope(name);
          await painted(name, `scope ${name}`);
          if (name === "n252") assert.match(await page.evaluate(() => document.querySelector("[aria-busy]")?.innerText ?? ""), /内存占用\s*41\.2%/);
          if (name === "n199") assert.ok(!/NaN|Infinity/.test(await bodyText(page)));
        }
        for (const w of ["1h", "6h", "24h", "7d"]) {
          await page.click({ text: w, selector: "[role=radio] .ui-seg__text:not(.ui-seg__text-bold)" });
          await painted(`近 ${w}`, `window ${w}`);
        }
        await assertNoOverflow(page, "hardware");
      });
    });

    test("J-UI-05 Devices drawer paints on the click; every route and retired route renders clean", async () => {
      await journey("J-UI-05", viewport, "local-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        server.state.latencyMs = 900;
        if (mobile) await openMobileNav(page);
        await clickBtn(page, "设备与访问");
        await page.frames(2);
        assert.equal(await page.evaluate(() => [...document.querySelectorAll("aside[role=dialog]")].at(-1)?.querySelector("h2")?.innerText ?? null), "设备与访问");
        server.state.latencyMs = 0;
        await page.waitForText("MacBook · Chrome", { timeout: 10_000 });
        await page.waitForText("iPhone · Safari");
        assertHeaderRow(await drawerHeader(page), "devices drawer");
        await assertNoOverflow(page, "devices drawer");
        await page.press("Escape");
        await waitNoDialog(page);

        const routes = [
          ["#/fleet", "#/fleet"], ["#/home", "#/fleet"], ["#/inbox", "#/inbox"], ["#/missions", "#/missions"], ["#/projects", "#/missions"],
          ["#/agents", "#/agents"], ["#/chat", "#/agents"], ["#/features", "#/features"], ["#/automation", "#/automation"],
          ["#/settings", "#/settings"], ["#/settings/policies", "#/settings/policies"], ["#/cost", "#/cost"],
          ["#/hardware", "#/hardware"], ["#/scorecard", "#/scorecard"], ["#/grading", "#/grading"], ["#/sessions", "#/sessions"],
          ["#/show", "#/show"], ["#/rsi", "#/missions"], ["#/coverage", "#/features/coverage"], ["#/alerts", "#/inbox"], ["#/storage", "#/hardware"],
        ];
        for (const [hash, lands] of routes) {
          await setHash(page, hash);
          await page.waitFor((w) => location.hash === w || location.hash.startsWith(`${w}/`), { what: `${hash} → ${lands}` }, lands);
          await page.waitFor(() => document.querySelector("main") !== null && !document.querySelector("main [aria-busy=true]"), { what: `${hash} renders` });
          await sleep(500);
          assert.ok(!/出错了|Something went wrong|Invalid .* response|NaN/.test(await bodyText(page)), `${hash}: error or NaN`);
          await assertNoOverflow(page, hash);
          assert.deepEqual(page.errors, [], hash);
        }
      });
    });

    test("J-UI-06 Background polling: Home reads one answer; off it, Home's reads slow down and the map is not polled every 4 s", async () => {
      await journey("J-UI-06", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        await sleep(1_000);
        let from = Date.now();
        await sleep(11_000);
        const countSince = (pat) => server.find(pat).filter((e) => e.at >= from).length;
        assert.ok(countSince(/^\/api\/home$/) >= 2);
        for (const [pat, most] of [[/^\/api\/fleet$/, 1], [/^\/api\/attention$/, 1], [/^\/api\/approvals$/, 0], [/^\/api\/alerts$/, 0]]) {
          assert.ok(countSince(pat) <= most, `${pat}: ${countSince(pat)} > ${most}`);
        }
        for (const [hash, label] of [["#/features", "能力地图"], ["#/hardware", "硬件监控"]]) {
          await setHash(page, hash);
          await page.waitForText(label);
          await sleep(1_500);
          from = Date.now();
          await sleep(8_000);
          for (const [pat, most] of [[/^\/api\/home$/, 1], [/^\/api\/fleet$/, 1], [/^\/api\/attention$/, 1], [/^\/api\/approvals$/, 1], [/^\/api\/features$/, 1], [/^\/api\/hardware$/, 4]]) {
            assert.ok(countSince(pat) <= most, `${hash} ${pat}: ${countSince(pat)} > ${most}`);
          }
        }
      }, { prepare: (s) => { s.streamReady = false; } });
    });

    test("J-UI-07 Feature map: default mind map + blocker banner show and clear, view modes and Coverage switch cleanly", async () => {
      await journey("J-UI-07", viewport, "remote-operator", "#/features", async (page) => {
        await page.waitForText("主干检查 check-web 失败");
        const pressed = (label) => page.evaluate((w) => [...document.querySelectorAll("button[aria-pressed=true]")].some((b) => b.innerText.trim() === w), label);
        assert.ok((await pressed("导图")) && (await page.exists('[data-mindmap-root="true"]')));
        for (const [label, sel, where] of [["依赖", '[data-spine-scroll-shell="true"]', "active spine"], ["状态", 'section[aria-label="已上线"]', "state columns"]]) {
          await page.click({ text: label, selector: "button" });
          await page.waitForElement(sel);
          assert.ok(await pressed(label));
          await assertNoOverflow(page, where);
        }
        await page.click({ text: "覆盖", selector: "button" });
        await waitHash(page, "#/features/coverage", "Coverage route");
        await page.waitForText("文件覆盖");
        await page.waitForText("依赖真值校验");
        assert.ok(!/Invalid coverage response|无法/.test(await bodyText(page)));
        await assertNoOverflow(page, "coverage");
        await page.click({ text: "导图", selector: "button" });
        await waitHash(page, "#/features", "back to map");
        await page.waitForElement('[data-mindmap-root="true"]');

        server.state.blocker = false;
        await setHash(page, "#/fleet");
        await page.waitForText("待你处理");
        await setHash(page, "#/features");
        await page.waitFor(() => !document.body.innerText.includes("主干检查 check-web 失败") && document.querySelector("[data-mindmap-root]") !== null, { what: "banner clears" });
        await assertNoOverflow(page, "feature map");
      });
    });

    test("J-UI-08 Master drawer and navigation: aligned header, every primary view reachable, no overflow", async () => {
      await journey("J-UI-08", viewport, "remote-operator", "#/fleet", async (page) => {
        await page.waitForText("待你处理");
        await page.click({ label: "发消息给主控", selector: "button" });
        await page.waitForElement('aside[role=dialog] section[aria-label="发消息给主控"] textarea');
        const header = await drawerHeader(page);
        assert.equal(header.title, "主控");
        assertHeaderRow(header, "master drawer");
        assert.ok(inside(await page.rect("aside[role=dialog] textarea"), header.dialog));
        await assertNoOverflow(page, "master drawer");
        await page.click("aside[role=dialog] header button[data-drawer-close]");
        await waitNoDialog(page);

        for (const [view, label] of [["missions", "项目"], ["agents", "对话"], ["automation", "自动化"], ["settings", "设置"], ["fleet", "首页"]]) {
          if (mobile) {
            await openMobileNav(page);
            await page.click({ text: label, selector: '[aria-label="侧边导航栏"] nav button', exact: false });
            await waitGone(page, '[aria-label="侧边导航栏"]', "menu closes");
            await page.waitFor((w) => document.querySelector("header.md\\:hidden > span")?.innerText === w, { what: `top bar ${label}` }, label);
          } else {
            await page.click({ text: label, selector: "aside nav button", exact: false });
            await page.waitFor((w) => document.querySelector("aside nav button[aria-current=page]")?.innerText.split("\n")[0].trim() === w, { what: `${label} current` }, label);
          }
          await waitHash(page, `#/${view}`, `#/${view}`, true);
          await sleep(300);
          await assertNoOverflow(page, `#/${view}`);
        }
      });
    });

    test(
      "J-UI-09 Observe viewport (PR 2B #452 R3): 160x32 grid, strict ticket contract, ack-only stream, " +
        "1012 drain drop-hit-test + live recovery, post-ready 1000 terminal-exit unmount + Retry ticket, " +
        "snapshot toggle, width geometry + F4 wrap, Direct Keyboard guarded snapshot, dark ANSI palette in both themes",
      async () => { await journey("J-UI-09-observe-452", viewport, "observe-452", `#/agents/${OBSERVE_ADDRESS}`, (page) => runJUi09ObserveHappy(page, mobile)); },
    );

    test("J-UI-09b Observe 403 fallback (PR 2B #452 R2): compact non-retryable strip, uncovered marker via elementFromPoint, strict ticket headers, 2s snapshot cadence", async () => {
      await journey("J-UI-09b-observe-ext-403", viewport, "observe-ext-403", `#/agents/${OBSERVE_EXT_ADDRESS}`, runJUi09ObserveForbidden);
    });

    test("J-UI-09c Observe scope switch (PR 2B R2 P1-3): 403 agent A fallback clears when the scoped selection moves to live B", async () => {
      await journey("J-UI-09c-switch-scope", viewport, OBSERVE_SWITCH_SCENARIO, `#/agents/${OBSERVE_EXT_ADDRESS}`, (page) => runJUi09SwitchScope(page, mobile));
    });

    test("J-UI-09d Observe responsive visibility (PR 2B R2 P1-8): mobile bare list opens no socket; tap/Back/re-tap gate the viewport", async () => {
      await journey("J-UI-09d-mobile-visibility", viewport, OBSERVE_SWITCH_SCENARIO, "#/agents", (page) => runJUi09MobileVisibility(page, mobile));
    });

    test("J-UI-09e Host agents are visible, snapshot-only, and distinct from archive updates", async () => {
      await journey("J-UI-09e", viewport, OBSERVE_SWITCH_SCENARIO, "#/agents", async (page) => {
        const host = '[data-agent-row-address="n252/proc-712"]';
        await page.waitForElement(host);
        await waitAttr(page, host, "data-agent-status", "working", "host is working");
        await page.waitForText("Review build");
        await page.waitForElement('[data-testid="recent-sources"] a');
        await assertNoOverflow(page, "J-UI-09e overview");
        await page.click('[data-status-filter="working"]');
        await waitGone(page, '[data-testid="recent-sources"]', "archive excluded from running");
        await page.click(host);
        await page.waitForText("只读快照");
        await page.waitForText(OBSERVE_UNDERLAY_MARKER);
        assert.equal(postsOf(/\/attach-ticket$/).length + server.attach.upgrades.length, 0);
        await page.click("[data-mobile-back]");
        await page.waitForElement('[data-testid="recent-sources"] a');
        await page.click('[data-testid="recent-sources"] a');
        await waitHash(page, "#/sessions?tab=archive&node=mac24&source=t3_code", "scoped archive");
        await page.waitForText("transcript.jsonl");
        assert.ok(server.find(/^\/api\/raw-sessions$/).some((r) => r.search?.includes("node=mac24") && r.search.includes("source=t3_code")));
      });
    });

    test("J-UI-10 Five-entry IA (#738): deep-link refresh, browser back/forward, policy-inherited new chat, detail-to-trace/grading, and read-only hiding", async () => {
      await journey("J-UI-10-operator", viewport, "remote-operator", "#/missions?mission=4&task=812", async (page) => {
        await page.waitForText("Spawn self-iteration");
        await page.waitForElement('[data-testid="task-open-trace"]');
        assert.equal(await page.evaluate(() => location.hash), "#/missions?mission=4&task=812");

        await page.evaluate(() => location.reload());
        await page.waitForElement('[data-testid="task-open-trace"]');
        assert.equal(await page.evaluate(() => location.hash), "#/missions?mission=4&task=812");

        await page.click('[data-testid="task-open-grading"]');
        await waitHash(page, "#/grading", "grading route", true);
        await page.waitForElement('[data-testid="project-context-bar"]');
        await page.waitForText("返回项目：Spawn self-iteration");
        await assertNoOverflow(page, "J-UI-10 grading");

        await page.evaluate(() => history.back());
        await waitHash(page, "#/missions?mission=4&task=812", "Back restores task");
        await page.evaluate(() => history.forward());
        await waitHash(page, "#/grading", "Forward restores grading", true);

        await page.click('[data-testid="project-context-bar"] a');
        await waitHash(page, "#/missions?mission=4&task=812", "back bar returns");
        await page.click('[data-testid="projects-new-chat"]');
        await page.waitForElement('[data-testid="inherited-policy-card"]');
        await page.waitForText("已默认继承");
        assert.equal(await page.exists('[data-testid="toggle-policy-override"]'), false);
        await page.waitForElement('[data-testid="new-chat-delivery"]');
        server.clear();
        await page.click("#new-chat-prompt");
        await page.type("Verify the first task deliverables.");
        await page.click('[data-testid="new-chat-submit"]');
        await page.waitForElement('[data-testid="new-chat-delivered"]');
        const masterWrites = writePosts(/^\/api\/master\/message$/);
        assert.equal(masterWrites.length, 1);
        assertFields(masterWrites[0].body, { text: "Verify the first task deliverables.", mode: "auto" });
        assert.equal(masterWrites[0].body.text.includes("[policy-override:"), false);
        assert.deepEqual(masterWrites[0].body.context, { kind: "mission", id: 4, title: "Spawn self-iteration" });
        await assertNoOverflow(page, "J-UI-10 new chat");
      });

      await journey("J-UI-10-readonly", viewport, "remote-readonly", "#/missions?mission=4&task=812", async (page) => {
        await page.waitForText("Spawn self-iteration");
        await page.waitForElement('[data-testid="task-open-trace"]');
        for (const sel of [
          '[data-testid="projects-new-chat"]', '[data-testid="project-new-task"]',
          '[data-testid="task-takeover"]', '[data-testid="task-accept-master"]', 'button[aria-label="发消息给主控"]',
        ]) assert.equal(await page.exists(sel), false, `read-only hides ${sel}`);
        await setHash(page, "#/automation");
        await page.waitForElement('[data-testid="automation-runtime-scope"]');
        assert.equal(await page.exists('button[title^="暂停"]'), false);
        await assertNoOverflow(page, "J-UI-10 readonly");
      });
    });

    test("J-UI-12 Raw archive (#/sessions?tab=archive): tab switch, session decrypt, turn cards render with zero abort loop", async () => {
      await journey("J-UI-12-raw-archive", viewport, "remote-operator", "#/sessions", async (page) => {
        await clickBtn(page, "原始归档");
        await waitHash(page, "#/sessions?tab=archive", "archive tab hash");
        await page.waitForText("已复用存储密钥直读");
        await page.waitForElement("main aside button");
        await page.click("main aside button");
        await page.waitForText(RAW_ARCHIVE_PROMPT);
        await page.waitForText(RAW_ARCHIVE_REPLY);
        await sleep(600);
        const res = await page.evaluate(() => ({
          turns: document.querySelectorAll("main section article").length,
          text: document.body.innerText,
        }));
        assert.equal(res.turns, 2, "two parsed conversation turn cards render");
        assert.ok(!/AbortError|signal is aborted|出错了|Invalid .* response/i.test(res.text), "no abort or error text");
        assert.equal(server.find(/^\/api\/raw-sessions\/segments\/901\/plaintext$/).length, 1, "plaintext fetched once (no abort loop)");
        assert.ok(server.find(/^\/api\/raw-sessions$/).length <= 2, "index + segment manifest fetched without loop");
        await page.evaluate(() => location.reload());
        await waitHash(page, "#/sessions?tab=archive", "reload keeps archive tab");
        await page.waitForText(RAW_ARCHIVE_REPLY);
        await assertNoOverflow(page, "J-UI-12 raw archive");
      });
    });
  });
}

const ALL_PRIMARY_ROUTES = [
  ["fleet", "#/fleet"], ["inbox", "#/inbox"], ["graft", "#/graft"], ["missions", "#/missions"], ["features", "#/features"],
  ["coverage", "#/features/coverage"], ["agents", "#/agents"], ["sessions", "#/sessions"],
  ["automation", "#/automation"], ["settings", "#/settings"], ["policies", "#/settings/policies"],
  ["cost", "#/cost"], ["hardware", "#/hardware"], ["grading", "#/grading"],
  ["scorecard", "#/scorecard"], ["show", "#/show"],
];
const ZH_RAW_LEAKS = /疑似|\b(Show the whole |Could not read the |agents running|events \/ min|git-tracked|Suppressed within cycle)\b/;

for (const vp of [VIEWPORTS.desktop, VIEWPORTS.mobile]) {
  describe(`${vp.name} ${vp.width}×${vp.height}`, { skip: chrome ? false : "no Chrome or Chromium on this host" }, () => {
    test("J-UI-13 Cost 4-tier/node_usage and Subscriptions split future resets render accurately", async () => {
      await journey("J-UI-13", vp, "remote-operator", "#/cost", async (page) => {
        await page.waitForElement('[data-testid="cost-billing-tiers"]');
        await page.waitForElement('[data-testid="cost-node-usage"]');
        assert.ok((await page.evaluate(() => document.querySelector('[data-cost-tiles]')?.textContent ?? "")).includes("$79.92"), `${vp.name} #/cost top tiles should combine remote + node_usage ($79.92)`);
        assert.equal(await page.exists('[data-testid="cost-local-sessions"]'), false, `${vp.name} #/cost legacy cost-local-sessions card must be removed`);
        const costText = await bodyText(page);
        for (const chip of ["reported", "stale", "no_collector", "unreachable"]) {
          assert.ok(await page.exists(`[data-node-status="${chip}"]`), `${vp.name} #/cost missing status chip ${chip}`);
        }
        assert.ok(await page.exists('[data-testid="cost-node-usage"] [data-cost-unpriced]'), `${vp.name} #/cost missing unpriced mark on node_usage`);
        assert.ok(await page.exists('[data-testid="cost-node-deduped"]'), `${vp.name} #/cost missing deduped badge`);
        assert.ok(costText.includes("vultr-astergate"), `${vp.name} #/cost missing vultr-astergate proxy node`);
        assert.ok(costText.includes("deepseek-v4p1-flash-1214-ultrafast"), `${vp.name} #/cost missing normalized model`);
        assert.ok(costText.includes("ark/kuka-t"), `${vp.name} #/cost truncated free model past 8 rows`);
        assert.equal(await page.evaluate(() => document.querySelectorAll('[data-testid="cost-node-models"] li').length), 11, `${vp.name} #/cost should show all 11 node_usage models`);
        await page.click('[data-testid="cost-node-tier-internal_free"]');
        assert.equal(await page.evaluate(() => document.querySelectorAll('[data-testid="cost-node-models"] li').length), 2, `${vp.name} #/cost internal_free filter should show 2 models`);
        await page.click('[data-testid="cost-node-tier-external_key"]');
        assert.equal(await page.evaluate(() => document.querySelectorAll('[data-testid="cost-node-models"] li').length), 1, `${vp.name} #/cost external_key filter should show 1 model`);
        await page.click('[data-testid="cost-node-tier-all"]');
        assert.ok(costText.includes("Owner"), `${vp.name} #/cost missing owner cash estimate`);
        await assertNoOverflow(page, `${vp.name} #/cost`);
        assert.deepEqual(page.errors, [], `${vp.name} #/cost console errors`);

        await setHash(page, "#/settings/subscriptions");
        await page.waitForElement('[data-testid="subscriptions-frontier-grid"]');
        await page.waitForElement('[data-testid="subscriptions-other-grid"]');
        const subText = await bodyText(page);
        assert.ok(!/重置 刚刚|resets just now/.test(subText), `${vp.name} #/settings/subscriptions showed resets just now for future reset`);
        assert.ok(/小时后|in \d+h/.test(subText), `${vp.name} #/settings/subscriptions missing 5h future countdown`);
        assert.ok(/天后|in \d+d/.test(subText), `${vp.name} #/settings/subscriptions missing weekly future countdown`);
        assert.ok(subText.includes("节点采集流量") || subText.includes("Fleet node usage"), `${vp.name} #/settings/subscriptions missing fleet node usage traffic`);
        await page.evaluate(() => {
          const el = document.querySelector('[data-testid="subscriptions-ops-details"]');
          if (el) el.open = true;
        });
        await sleep(150);
        const opsText = await page.evaluate(() => document.querySelector('[data-testid="subscriptions-ops-details"]')?.innerText ?? "");
        assert.ok(!/重置 刚刚|resets just now/.test(opsText), `${vp.name} local_quotas showed resets just now`);
        assert.ok(/5h\s+85%.*(?:小时后|in \d+h)/.test(opsText), `${vp.name} local_quotas missing 5h future reset`);
        assert.ok(/(?:周|wk)\s+72%.*(?:天后|in \d+d)/.test(opsText), `${vp.name} local_quotas missing weekly future reset`);
        await assertNoOverflow(page, `${vp.name} #/settings/subscriptions`);
        assert.deepEqual(page.errors, [], `${vp.name} #/settings/subscriptions console errors`);
      });
    });
  });
}

for (const vp of [VIEWPORTS.tablet, VIEWPORTS.narrow]) {
  describe(`${vp.name} ${vp.width}×${vp.height}`, { skip: chrome ? false : "no Chrome or Chromium on this host" }, () => {
    test("J-UI-11 Full 16-route layout, card containment, and zh-i18n sweep", async () => {
      await journey("J-UI-11", vp, "remote-operator", "#/fleet", async (page) => {
        for (const [id, hash] of ALL_PRIMARY_ROUTES) {
          await setHash(page, hash);
          await page.waitFor(() => document.querySelector("main") !== null && !document.querySelector("main [aria-busy=true]"), { what: `${vp.name} ${hash} renders` });
          await sleep(450);
          const text = await bodyText(page);
          assert.ok(!/出错了|Something went wrong|Invalid .* response|NaN|\[object Object\]/.test(text), `${vp.name} ${hash}: error or NaN`);
          assert.ok(!ZH_RAW_LEAKS.test(text), `${vp.name} ${hash}: raw English leak (${text.match(ZH_RAW_LEAKS)?.[0]})`);
          await assertNoOverflow(page, `${vp.name} ${hash}`);
          if (SHOTS) await page.screenshot(join(SHOTS, `route-${id}-${vp.name}.png`)).catch(() => undefined);
        }
      });
    });
  });
}

for (const vp of [VIEWPORTS.mobile, VIEWPORTS.tablet]) {
  describe(`iOS Safari PWA ${vp.name} ${vp.width}×${vp.height}`, { skip: chrome ? false : "no Chrome or Chromium on this host" }, () => {
    test("J-UI-14 iOS Safari PWA manifest, SW safety, anti-zoom CSS, and #/push terminal cards", async () => {
      await journey("J-UI-14", vp, "local-operator", "#/fleet", async (page) => {
        // 1. iOS standalone meta tags + manifest + SW safety
        const pwa = await page.evaluate(async () => {
          const meta = (n) => document.querySelector(`meta[name="${n}"]`)?.content ?? null;
          const manifestRes = await fetch("/manifest.webmanifest");
          const manifest = manifestRes.ok ? await manifestRes.json() : null;
          const swRes = await fetch("/sw.js");
          const swText = swRes.ok ? await swRes.text() : "";
          return {
            capable: meta("apple-mobile-web-app-capable"),
            title: meta("apple-mobile-web-app-title"),
            statusBar: meta("apple-mobile-web-app-status-bar-style"),
            viewport: meta("viewport"),
            appleIcon: document.querySelector('link[rel="apple-touch-icon"]')?.getAttribute("href") ?? null,
            manifestLink: document.querySelector('link[rel="manifest"]')?.getAttribute("href") ?? null,
            manifestStatus: manifestRes.status,
            display: manifest?.display ?? null,
            iconsCount: manifest?.icons?.length ?? 0,
            swStatus: swRes.status,
            swSkipsApi: swText.includes('!url.pathname.startsWith("/api/")'),
            swSkipsAuth: swText.includes('!request.headers.has("Authorization")') && swText.includes('!url.searchParams.has("token")'),
          };
        });
        assert.equal(pwa.capable, "yes", "apple-mobile-web-app-capable must be yes");
        assert.equal(pwa.title, "Spawn", "apple-mobile-web-app-title must be Spawn");
        assert.ok(pwa.statusBar, "apple-mobile-web-app-status-bar-style must exist");
        assert.ok((pwa.viewport ?? "").includes("viewport-fit=cover"), "viewport-fit=cover required for iPhone safe-area");
        assert.ok(pwa.appleIcon && pwa.manifestLink, "apple-touch-icon and manifest links required");
        assert.equal(pwa.manifestStatus, 200);
        assert.equal(pwa.display, "standalone");
        assert.ok(pwa.iconsCount >= 1);
        assert.equal(pwa.swStatus, 200);
        assert.equal(pwa.swSkipsApi, true, "sw.js must never cache /api/");
        assert.equal(pwa.swSkipsAuth, true, "sw.js must never cache Authorization or token requests");

        // 2. iOS Safari anti-zoom 16px rule present in built stylesheet
        const assetsDir = join(process.cwd(), "dist", "assets");
        const cssFiles = readdirSync(assetsDir).filter((f) => f.endsWith(".css"));
        const cssBundle = cssFiles.map((f) => readFileSync(join(assetsDir, f), "utf8")).join("\n");
        assert.ok(cssBundle.includes("-webkit-touch-callout:none") || cssBundle.includes("-webkit-touch-callout: none"), "missing iOS @supports anti-zoom rule");
        assert.ok(cssBundle.includes("16px"), "missing 16px editable input floor");

        // 3. Push cards: delivered, failed, invalid fail-closed, and needs_decision approval action
        const mkHash = (card) => `#/push?p=${encodeURIComponent(JSON.stringify(card))}`;
        await setHash(page, mkHash({ title: "iOS 交付卡片", status: "delivered", cost_micro_usd: 15000, link: "/#/missions" }));
        await page.waitForText("iOS 交付卡片");
        assert.ok((await bodyText(page)).includes("已交付"));
        await assertNoOverflow(page, `J-UI-14 delivered ${vp.name}`);

        await setHash(page, mkHash({ title: "iOS 失败卡片", status: "failed", cost_micro_usd: 2500, link: "/#/missions" }));
        await page.waitForText("iOS 失败卡片");
        assert.ok((await bodyText(page)).includes("失败"));

        await setHash(page, "#/push?p=not-valid-json");
        await page.waitForText("没有可展示的推送卡片");

        server.clear();
        await setHash(page, mkHash({
          title: "iOS 审批卡片", status: "needs_decision", cost_micro_usd: 8000,
          link: "/#/inbox", session_id: PROMPTED,
        }));
        await page.waitForText("iOS 审批卡片");
        await page.waitForText("批准");
        assert.equal(server.find(/^\/api\/approvals\/.+\/act$/, "POST").length, 0, "push card must never auto-POST on load");
        await assertNoOverflow(page, `J-UI-14 needs_decision ${vp.name}`);
        const approveH = await page.evaluate(() => {
          const btn = [...document.querySelectorAll("button")].find((b) => b.textContent?.trim() === "批准");
          return btn ? Math.round(btn.getBoundingClientRect().height) : 0;
        });
        assert.ok(approveH >= 36, `approve button height too small: ${approveH}px`);
        if (SHOTS) await page.screenshot(join(SHOTS, `ios-pwa-push-${vp.name}.png`)).catch(() => undefined);
        await clickBtn(page, "批准");
        await waitForAttach(() => server.find(/^\/api\/approvals\/.+\/act$/, "POST").length === 1, "push card approve POST", 8_000);
        const actReq = server.find(/^\/api\/approvals\/.+\/act$/, "POST")[0];
        assert.ok(actReq.headers["idempotency-key"], "push approve must carry Idempotency-Key");
        await page.waitForText("已处理");
        const approveDisabled = await page.evaluate(() => {
          const btn = [...document.querySelectorAll("button")].find((b) => b.textContent?.trim() === "批准");
          return btn ? btn.disabled : false;
        });
        assert.equal(approveDisabled, true, "approve button must stay disabled after verdict.ok");

        // 4. Settings subnav scrolls active tab fully into view on narrow mobile viewports (no right-edge clip)
        for (const [hash, anchor, label] of [
          ["#/scorecard", "系统交付综合分", "scorecard"],
          ["#/grading", "模型评估与路由", "grading"],
          ["#/hardware", "硬件监控", "hardware"],
        ]) {
          await setHash(page, hash);
          await page.waitForText(anchor);
          const tabVisible = await page.evaluate(() => {
            const a = document.querySelector('nav a[aria-current="page"]');
            const n = a?.closest("nav");
            if (!a || !n) return false;
            const ar = a.getBoundingClientRect();
            const nr = n.getBoundingClientRect();
            return ar.left >= nr.left - 1 && ar.right <= nr.right + 1;
          });
          assert.equal(tabVisible, true, `J-UI-14 active ${label} subnav tab must stay unclipped on ${vp.name}`);
          await assertNoOverflow(page, `J-UI-14 ${label} ${vp.name}`);
        }
        assert.deepEqual(page.errors, [], `J-UI-14 console errors on ${vp.name}`);
      });
    });
  });
}
