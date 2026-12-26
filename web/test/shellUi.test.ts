// Shell, navigation, composer, input, i18n, show, and route-guard contracts.
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { test } from "node:test";
import * as NAV from "../src/navigation.ts";
import * as CE from "../src/composerErgonomics.ts";
import * as CTG from "../src/composerTypingGuard.ts";
import * as IN from "../src/input.ts";
import * as CP from "../src/commandPalette.ts";
import * as I18N from "../src/i18n.ts";
import * as SHOW from "../src/show.ts";
import * as CRL from "../src/chunkReloadGuard.ts";
import * as BP from "../src/beautifulPrimitives.ts";
import * as KA from "../src/keptAnswer.ts";
import * as RP from "../src/routePrefetch.ts";
import * as REB from "../src/routeErrorBoundary.ts";

test("navigation vocabulary and hash helpers", () => {
  assert.ok(NAV.ALL_NAV_VIEWS.length >= 5);
  assert.ok(NAV.FIVE_ENTRIES.length >= 1);
  assert.ok(Array.isArray(NAV.RETIRED_ROUTES));
  assert.deepEqual(NAV.retiredRoute("#/alerts"), { view: "inbox", detail: null });
  assert.equal(NAV.retiredRoute("#/fleet"), null);
  assert.equal(NAV.routeContextFromHash("#/cost?mission=4").missionId, 4);
  assert.equal(NAV.missionTargetFromHash("#/missions?mission=7").missionId, 7);
  let prevented = false;
  let navigated: string | null = null;
  NAV.handleHashLinkClick(
    { button: 0, metaKey: false, ctrlKey: false, shiftKey: false, altKey: false, preventDefault: () => { prevented = true; } },
    "#/fleet",
    (h) => { navigated = h; },
  );
  assert.equal(prevented, true);
  assert.equal(navigated, "#/fleet");
  assert.ok(NAV.SETTINGS_TABS.length >= 1);
});

test("i18n locale normalization and translation", () => {
  assert.equal(I18N.normalizeLocale("zh"), "zh");
  assert.ok(["en", "zh"].includes(I18N.normalizeLocale("fr")));
  assert.ok(I18N.LOCALE_CHOICES.includes("en"));
  assert.equal(I18N.tr("zh", "中文", "English"), "中文");
  assert.equal(I18N.tr("en", "中文", "English"), "English");
  I18N.setLocale("en");
  assert.ok(I18N.navLabel("fleet", "en").length > 0);
});

test("command palette navigation and filtering", () => {
  assert.equal(CP.nextActiveIndex(0, 1, 3), 1);
  assert.equal(CP.nextActiveIndex(2, 1, 3), 0);
  assert.equal(CP.isPaletteShortcut({ key: "k", ctrlKey: true } as never), true);
  const items = [
    { id: "a", title: "Fleet Overview", keywords: ["agents"] },
    { id: "b", title: "Cost", keywords: ["spend"] },
  ] as never;
  assert.equal(CP.filterPaletteItems(items, "fleet").length, 1);
});

test("composer scoped draft blocks and typing guard", () => {
  const blocks = CE.draftBlocks("hello", []);
  assert.deepEqual(CE.splitBlocks(blocks), { text: "hello", folds: [] });
  assert.equal(CTG.COMPOSER_TYPING_IDLE_MS > 0, true);
  const guard = CTG.typingGuard();
  assert.equal(CTG.isTyping(guard, 1000), false);
  const active = CTG.noteKeystroke(guard, 1000);
  assert.equal(CTG.isTyping(active, 1100), true);
});

test("input state machine helpers", async () => {
  assert.ok(IN.MAX_INPUT_TEXT > 0);
  assert.match(IN.newKey(), /^[0-9a-f-]+$/i);
  assert.ok(IN.textProblem("   ") !== null);
  assert.equal(IN.textProblem("hello"), null);
  assert.equal(IN.probeVerdict(200, { writable: true }).state, "yes");
  assert.deepEqual(IN.sendAnswer(200, { command_id: 7 }), { ok: true, command_id: 7 });
  assert.equal(IN.keepsKey(409), false);
  assert.equal(IN.keepsKey(500), true);
  let got = "";
  const poller = IN.serialPoll(async () => "ok", (v) => { got = v; });
  await poller.tick();
  assert.equal(got, "ok");
  poller.stop();
});

test("kept answer and pixel grid delays", () => {
  assert.deepEqual(KA.keptAnswer("a", "b"), { shown: "a", refreshing: false });
  assert.deepEqual(KA.keptAnswer(null, "b"), { shown: null, refreshing: false });
  assert.equal(BP.pixelCellDelayMs(5), 360);
  assert.equal(BP.PIXEL_GRID_DELAYS_MS.length, 9);
});

test("show and chunk reload guard", () => {
  assert.ok(SHOW.PLACES.length >= 1);
  assert.ok(SHOW.effectsOf({ kind: "tool_call", agent: "supervisor" } as never).length >= 1);
  assert.equal(CRL.reloadForStaleChunk(), false);
});

test("route prefetch and error boundary state transitions", () => {
  assert.equal(RP.shouldSkipIdlePrefetch(null), false);
  assert.equal(RP.shouldSkipIdlePrefetch({ saveData: true }), true);
  assert.ok(REB.isChunkLoadError(new Error("Loading chunk 1 failed")));
  const initial = REB.createRouteErrorState("k1");
  assert.equal(initial.hasError, false);
  const retried = REB.retryRouteErrorState({ ...initial, hasError: true, message: "boom" });
  assert.equal(retried.hasError, false);
  assert.equal(retried.retryNonce, 1);
});

test("typography contract pins self-hosted Inter Variable, metric fallback, OpenType features, and tracking scale", () => {
  const indexHtml = readFileSync(new URL("../index.html", import.meta.url), "utf8");
  const indexCss = readFileSync(new URL("../src/index.css", import.meta.url), "utf8");
  const baseCss = readFileSync(new URL("../src/styles/base.css", import.meta.url), "utf8");
  const tokensCss = readFileSync(new URL("../src/styles/tokens.css", import.meta.url), "utf8");

  assert.ok(existsSync(new URL("../src/assets/fonts/inter-latin-wght-normal.woff2", import.meta.url)));
  assert.ok(existsSync(new URL("../src/assets/fonts/inter-latin-wght-italic.woff2", import.meta.url)));
  assert.match(indexHtml, /rel="preload"[\s\S]*inter-latin-wght-normal\.woff2[\s\S]*as="font"/);
  assert.match(indexCss, /font-family:\s*"Inter Variable"/);
  assert.match(indexCss, /font-family:\s*"Inter Fallback"/);
  assert.match(indexCss, /size-adjust:\s*107%/);
  assert.match(indexCss, /--font-serif:[\s\S]*Noto Serif SC/);
  assert.match(indexCss, /--font-literary:[\s\S]*LXGW WenKai/);
  assert.match(indexCss, /--font-mono:[\s\S]*PingFang SC/);
  assert.match(baseCss, /font-optical-sizing:\s*auto/);
  assert.match(baseCss, /font-kerning:\s*normal/);
  assert.match(baseCss, /line-break:\s*strict/);
  assert.match(baseCss, /text-autospace:\s*normal/);
  assert.match(baseCss, /\.prose-poetry/);
  assert.match(baseCss, /"cv05"\s*1/);
  assert.match(baseCss, /text-wrap:\s*balance/);
  assert.match(baseCss, /text-wrap:\s*pretty/);
  for (const step of ["micro", "caption", "label", "body", "body-lg", "title-sm", "title", "title-lg", "display-sm", "display"]) {
    assert.match(tokensCss, new RegExp(`--text-${step}--letter-spacing:`));
  }
});
