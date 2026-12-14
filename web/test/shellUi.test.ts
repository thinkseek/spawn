// Shell, navigation, composer, input, i18n, show, rsiProgress, and route-guard contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as NAV from "../src/navigation.ts";
import * as CE from "../src/composerErgonomics.ts";
import * as CTG from "../src/composerTypingGuard.ts";
import * as IN from "../src/input.ts";
import * as CP from "../src/commandPalette.ts";
import * as I18N from "../src/i18n.ts";
import * as SHOW from "../src/show.ts";
import * as RSI from "../src/rsiProgress.ts";
import * as CRL from "../src/chunkReloadGuard.ts";
import * as BP from "../src/beautifulPrimitives.ts";
import * as KA from "../src/keptAnswer.ts";
import * as RP from "../src/routePrefetch.ts";
import * as REB from "../src/routeErrorBoundary.ts";

test("navigation vocabulary and hash helpers", () => {
  assert.ok(NAV.ALL_NAV_VIEWS.length >= 5);
  assert.ok(NAV.FIVE_ENTRIES.length >= 1);
  assert.ok(Array.isArray(NAV.RETIRED_ROUTES));
  assert.deepEqual(NAV.retiredRoute("#/alerts"), { view: "fleet", detail: null });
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

test("composer ergonomics paste classification, blocks, stash and typing guard", () => {
  assert.equal(CE.classifyPaste("x".repeat(100), false, "p1").kind, "inline");
  assert.equal(CE.classifyPaste("x".repeat(40_000), false, "p2").kind, "fold");
  assert.equal(
    CE.resolveComposerKey(
      { key: "Enter", shiftKey: false, ctrlKey: false, metaKey: false, altKey: false, composing: false },
      { hasText: true, hasFolds: false, multiline: false, enterSends: true, stashCount: 0, cursorAtStart: false, cursorAtEnd: true } as never,
    ).kind,
    "send",
  );
  const blocks = CE.draftBlocks("hello", []);
  assert.equal(CE.serializeBlocks(blocks), "hello");
  assert.deepEqual(CE.splitBlocks(blocks), { text: "hello", folds: [] });
  assert.equal(CE.pushStash([], { text: "saved", folds: [], savedAtMs: 1 }).length, 1);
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

test("show, rsiProgress, and chunk reload guard", () => {
  assert.ok(SHOW.PLACES.length >= 1);
  assert.ok(SHOW.effectsOf({ kind: "tool_call", agent: "supervisor" } as never).length >= 1);
  const prog = RSI.settledProgress({ objectives: [{ state: "done" }, { state: "open" }] } as never);
  assert.equal(prog.total, 2);
  assert.match(RSI.progressTitle(prog), /of 2/);
  assert.equal(RSI.chartsProgress({ objectives: [{ state: "done" }] } as never), true);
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
