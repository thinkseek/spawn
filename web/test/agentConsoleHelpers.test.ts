// Unit tests for the R2 observe-surface pure helpers (Issue #452 PR 2B,
// Fix Brief R2 P1-2/P1-4/P1-7): the strictly passive copy-key predicate,
// the half-step fit font math, and the poll-cadence constants.
//
// Run: `node --test web/test/agentConsoleHelpers.test.ts` (Node 22 type
// stripping). agentConsoleHelpers.ts imports the JSX `../ui` module, so the
// same resolve/load hooks as agentsConsoleRendered.test.ts make `.tsx`
// loadable without adding anything to web/package.json.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

registerHooks({
  // Bundler-style extensionless relative imports under src.
  resolve(specifier, context, nextResolve) {
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(SRC) &&
      !/\.[cm]?[jt]sx?$/.test(specifier)
    ) {
      for (const suffix of [".ts", ".tsx"]) {
        const url = new URL(specifier + suffix, context.parentURL);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  // Node strips types but knows no JSX.
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = ts.transpileModule(readFileSync(new URL(url), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: {
        jsx: ts.JsxEmit.ReactJSX,
        module: ts.ModuleKind.ESNext,
        target: ts.ScriptTarget.ES2022,
      },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

const {
  FIT_FONT_MAX_PX,
  FIT_FONT_MIN_PX,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  fitScreenFontSize,
  observePassiveKey,
} = await import("../src/components/agents/agentConsoleHelpers.ts");

// ---------------------------------------------------------------------------
// P1-2: strictly passive key classification
// ---------------------------------------------------------------------------

test("observePassiveKey preserves only Ctrl/Cmd+C and Ctrl+Insert with a selection", () => {
  const copyChords: Array<{ key: string; ctrlKey?: boolean; metaKey?: boolean; altKey?: boolean }> = [
    { key: "c", ctrlKey: true },
    { key: "C", ctrlKey: true }, // Shift+C yields uppercase key
    { key: "c", metaKey: true },
    { key: "C", metaKey: true },
    { key: "Insert", ctrlKey: true },
    { key: "Insert", metaKey: true },
    // Ctrl+Shift+C still carries key "C"; the predicate names the chord by
    // the resulting key token, matching xterm's own copy handling.
    { key: "C", ctrlKey: true, shiftKey: true } as never,
  ];
  for (const event of copyChords) {
    assert.equal(observePassiveKey(event, true), true, `copy chord should pass: ${JSON.stringify(event)}`);
  }

  const blocked: Array<{ event: Parameters<typeof observePassiveKey>[0]; hasSelection: boolean }> = [
    // No selection -> never a copy chord.
    { event: { key: "c", ctrlKey: true }, hasSelection: false },
    { event: { key: "C", metaKey: true }, hasSelection: false },
    { event: { key: "Insert", ctrlKey: true }, hasSelection: false },
    // Alt is excluded (AltGr / menu chords must not be hijacked).
    { event: { key: "c", ctrlKey: true, altKey: true }, hasSelection: true },
    { event: { key: "C", metaKey: true, altKey: true }, hasSelection: true },
    // Non-copy keys even with modifiers + selection.
    { event: { key: "c" }, hasSelection: true },
    { event: { key: "C" }, hasSelection: true },
    { event: { key: "v", ctrlKey: true }, hasSelection: true },
    { event: { key: "x", ctrlKey: true }, hasSelection: true },
    { event: { key: "a", ctrlKey: true }, hasSelection: true },
    { event: { key: "Insert" }, hasSelection: true },
    { event: { key: "ArrowUp", ctrlKey: true }, hasSelection: true },
    { event: { key: "Enter", ctrlKey: true }, hasSelection: true },
    { event: { key: "Escape" }, hasSelection: true },
    { event: { key: "Tab" }, hasSelection: true },
    // Modifier flags absent/undefined.
    { event: { key: "c", ctrlKey: false, metaKey: false }, hasSelection: true },
  ];
  for (const { event, hasSelection } of blocked) {
    assert.equal(
      observePassiveKey(event, hasSelection),
      false,
      `non-copy event must be passive: ${JSON.stringify(event)} sel=${hasSelection}`,
    );
  }
});

// ---------------------------------------------------------------------------
// P1-4/F2/F3: fit font math on the fixed 160-column fixture grid
// ---------------------------------------------------------------------------

test("fitScreenFontSize clamps invalid measurements to the native max", () => {
  for (const width of [0, -1, -100, Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY]) {
    assert.equal(fitScreenFontSize(width, 160), FIT_FONT_MAX_PX, `width ${String(width)}`);
  }
  for (const cols of [0, -1, 1.5, Number.NaN, "160" as unknown as number]) {
    assert.equal(fitScreenFontSize(1200, cols), FIT_FONT_MAX_PX, `cols ${String(cols)}`);
  }
  // A bad ratio falls back to the 0.6 monospace advance.
  assert.equal(fitScreenFontSize(1152, 160, Number.NaN), 12);
  assert.equal(fitScreenFontSize(1152, 160, 0), 12);
});

test("fitScreenFontSize uses half-pixel floor steps inside [9.5, 12] for 160 cols", () => {
  const ratio = MONO_CHAR_ADVANCE_RATIO; // 0.6 -> cols*ratio = 96 px per 1px font
  // Width exactly fitting 12px.
  assert.equal(fitScreenFontSize(12 * 160 * ratio, 160), 12); // 1152
  // Just under 12: floor to 11.5 (never round up into overflow).
  assert.equal(fitScreenFontSize(1151, 160), 11.5);
  assert.equal(fitScreenFontSize(1140, 160), 11.5); // ideal 11.875 -> floor 11.5
  assert.equal(fitScreenFontSize(1100, 160), 11); // ideal 11.458 -> 11
  assert.equal(fitScreenFontSize(1050, 160), 10.5); // ideal 10.9375 -> 10.5
  assert.equal(fitScreenFontSize(1000, 160), 10); // ideal 10.4167 -> 10
  assert.equal(fitScreenFontSize(960, 160), 10); // ideal exactly 10
  assert.equal(fitScreenFontSize(959, 160), 9.5); // ideal 9.9896 -> floor 9.5
  // Below the floor band the floor is returned; the host scrolls horizontally.
  assert.equal(fitScreenFontSize(900, 160), FIT_FONT_MIN_PX);
  assert.equal(fitScreenFontSize(400, 160), FIT_FONT_MIN_PX);
  // Very wide host clamps at the native 12px (1:1 parity ceiling).
  assert.equal(fitScreenFontSize(2400, 160), FIT_FONT_MAX_PX);
  assert.equal(fitScreenFontSize(5000, 80), FIT_FONT_MAX_PX);
});

test("fitScreenFontSize honors a measured char advance ratio", () => {
  // ratio 1.0: one cell is exactly font-size px wide.
  assert.equal(fitScreenFontSize(1920, 160, 1), 12);
  assert.equal(fitScreenFontSize(1600, 160, 1), 10);
  assert.equal(fitScreenFontSize(1599, 160, 1), 9.5); // 9.99375 -> floor 9.5
  assert.equal(fitScreenFontSize(1400, 160, 1), 9.5); // 8.75 -> clamp floor
});

// ---------------------------------------------------------------------------
// P1-2 source contract: the live xterm viewport is strictly passive
// ---------------------------------------------------------------------------

test("AgentObserveViewport mounts xterm with disableStdin and an unconditional return-false key handler", () => {
  const viewportUrl = new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url);
  const source = readFileSync(viewportUrl, "utf8");
  assert.match(source, /disableStdin:\s*true/, "the Terminal is constructed with disableStdin: true");
  // The custom handler may best-effort mirror the copy chord to the clipboard,
  // but its ONLY return is the unconditional `return false` that tells xterm
  // never to map/cancel the key (so Escape/arrows/Enter keep defaults).
  const handlerMatch = source.match(
    /term\.attachCustomKeyEventHandler\(\(event:\s*KeyboardEvent\)\s*=>\s*\{([\s\S]*?)\n\s*return false;\s*\}\);/,
  );
  assert.ok(handlerMatch, "the attachCustomKeyEventHandler block ends with an unconditional return false");
  const body = handlerMatch[1];
  assert.ok(!/return\s+(true|event|undefined)/.test(body), "the handler never returns true or forwards the event");
  assert.ok(/observePassiveKey\(event,\s*term\.hasSelection\(\)\)/.test(body), "the copy-chord predicate is consulted with the live selection");
});

// ---------------------------------------------------------------------------
// P1-1/P1-2 source contract: the Direct-Kbd snapshot hint carries the exact
// bilingual pair prescribed by the R2 brief as a single tr(locale, …) call;
// the zh E2E journey asserts the rendered zh arm, this scan locks both arms.
// ---------------------------------------------------------------------------

test("AgentScreenPanel tags the Direct-Kbd hint and ships the exact zh/en copy pair", () => {
  const panelUrl = new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url);
  const source = readFileSync(panelUrl, "utf8");
  assert.match(
    source,
    /data-direct-kbd-snapshot-hint=""[\s\S]{0,400}?tr\(\s*locale\s*,\s*"直接键盘使用校验快照"\s*,\s*"Direct kbd uses guarded snapshot"\s*,\s*\)/,
    "the data-direct-kbd-snapshot-hint span renders the exact tr(locale, zh, en) pair",
  );
  // The hint is only offered to operators (the toggle itself is gated too).
  assert.match(
    source,
    /\{!isReadOnly && directKeyboard && \(\s*<span\s+data-direct-kbd-snapshot-hint=""/,
    "the hint renders only while Direct Keyboard is armed for a non-read-only role",
  );
});

// ---------------------------------------------------------------------------
// P1-7: poll cadence contract
// ---------------------------------------------------------------------------

test("snapshot poll cadence is 2s default and 5s while live is visible", () => {
  assert.equal(SNAPSHOT_POLL_MS, 2_000);
  assert.equal(SNAPSHOT_POLL_LIVE_MS, 5_000);
  assert.ok(SNAPSHOT_POLL_LIVE_MS > SNAPSHOT_POLL_MS);
});
