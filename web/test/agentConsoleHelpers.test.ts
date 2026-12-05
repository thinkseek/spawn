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
  estimateTextCols,
  fitScreenFontSize,
  measureCharAdvanceRatio,
  measureContentWidthPx,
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

test("AgentObserveViewport mounts xterm with disableStdin in passive observe mode and guards interactive stdin", () => {
  const viewportUrl = new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url);
  const source = readFileSync(viewportUrl, "utf8");
  assert.match(
    source,
    /disableStdin:\s*!interactive/,
    "the Terminal is constructed with disableStdin: !interactive (true in passive observe mode)",
  );
  // In passive observe mode (interactive=false), the copy handler returns false
  // on copy chords and the handler tail returns Boolean(interactive) (false).
  const handlerMatch = source.match(
    /term\.attachCustomKeyEventHandler\(\(event:\s*KeyboardEvent\)\s*=>\s*\{([\s\S]*?)\n\s*return Boolean\(interactive\);\s*\}\);/,
  );
  assert.ok(handlerMatch, "the attachCustomKeyEventHandler block ends with return Boolean(interactive)");
  const body = handlerMatch[1];
  assert.ok(!/return\s+(true|event|undefined)/.test(body), "the handler never returns true or forwards the event");
  assert.ok(/observePassiveKey\(event,\s*term\.hasSelection\(\)\)/.test(body), "the copy-chord predicate is consulted with the live selection");
  assert.match(body, /observePassiveKey\(event,\s*term\.hasSelection\(\)\)[\s\S]*?return false;/, "copy chords return false before interactive forwarding");
  assert.match(
    source,
    /if\s*\(interactive\)\s*\{\s*term\.onData\([\s\S]*?controller\?\.sendInput\(data\)/,
    "onData input forwarding is strictly guarded by interactive mode",
  );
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

// ---------------------------------------------------------------------------
// R3 P1/P2-1/P2-2 source contracts: state-bound live attr + drop hide rule,
// fallback unmount, effective-attach-only gate, console panel-presence reset,
// and the 768px tablet breakpoint. The browser journey (J-UI-09e) drives the
// same behavior end-to-end; these scans lock the wiring against regressions.
// ---------------------------------------------------------------------------

test("R3 P1: data-xterm-live is funneled strictly from controller state and the CSS hides the drop edge", () => {
  const viewportUrl = new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url);
  const viewport = readFileSync(viewportUrl, "utf8");
  // The single emitState funnel writes the attr from the ADT kind before
  // forwarding the state; no other path may leave a stale "1".
  assert.match(
    viewport,
    /const emitState = \(state: AttachConnectionState\): void => \{\s*if \(disposed\) return;\s*host\.dataset\.xtermLive = state\.kind === "live" \? "1" : "0";\s*onStateChangeRef\.current\?\.\(state\);\s*\};/,
    "emitState binds host.dataset.xtermLive to state.kind === 'live' through one funnel",
  );

  const cssUrl = new URL("../src/styles/spawn.css", import.meta.url);
  const css = readFileSync(cssUrl, "utf8");
  // Base host is hidden and hit-test transparent (pre-live and any drop).
  const baseRule = css.match(/\.agent-observe-host\s*\{([\s\S]*?)\}/);
  assert.ok(baseRule, ".agent-observe-host base rule exists");
  assert.match(baseRule[1], /visibility:\s*hidden/, "base host is visibility:hidden");
  assert.match(baseRule[1], /pointer-events:\s*none/, "base host is pointer-events:none");
  // Explicit drop-edge rule removes paint AND hit-testing immediately.
  const dropRule = css.match(/\.agent-observe-host\[data-xterm-live="0"\]\s*\{([\s\S]*?)\}/);
  assert.ok(dropRule, "[data-xterm-live='0'] rule exists");
  assert.match(dropRule[1], /visibility:\s*hidden/, "drop rule hides the host");
  assert.match(dropRule[1], /pointer-events:\s*none/, "drop rule removes pointer hit-testing");
  // Live edge restores both.
  const liveRule = css.match(/\.agent-observe-host\[data-xterm-live="1"\]\s*\{([\s\S]*?)\}/);
  assert.ok(liveRule, "[data-xterm-live='1'] rule exists");
  assert.match(liveRule[1], /visibility:\s*visible/, "live rule shows the host");
  assert.match(liveRule[1], /pointer-events:\s*auto/, "live rule restores pointer events");
});

test("R3 P1/P2-1: the panel mounts the viewport only for connecting/live/reconnecting and gates all chrome on attachGateOpen", () => {
  const panelUrl = new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url);
  const panel = readFileSync(panelUrl, "utf8");
  // Fallback (terminal_exited / retries_exhausted) unmounts the layer even
  // after a prior ready: the mount predicate enumerates the three phases.
  assert.match(
    panel,
    /\{attachGateOpen &&\s*\(effectiveAttach\.kind === "connecting" \|\|\s*effectiveAttach\.kind === "live" \|\|\s*effectiveAttach\.kind === "reconnecting"\) && \(/,
    "observe layer mounts only for connecting/live/reconnecting",
  );
  // The gate predicate is derived once and every toolbar/notice/layer block
  // is gated on it; raw attachState must not drive rendered chrome.
  assert.match(
    panel,
    /const effectiveObserveLive = observeLive && supportsLive;/,
    "effectiveObserveLive narrows observeLive by carrier live capability",
  );
  assert.match(
    panel,
    /const attachGateOpen = effectiveObserveLive && observeVisible && !directKeyboard;/,
    "attachGateOpen is the single effective gate predicate",
  );
  assert.ok(
    !/data-attach-state=\{attachState\.kind\}/.test(panel),
    "badge never reads raw attachState.kind",
  );
  assert.ok(
    !/disabled=\{attachState\.kind/.test(panel),
    "Retry disabled never reads raw attachState",
  );
  // Gate edges clear state and bump the scoped generation (render-phase
  // adjusted-state pattern with a seeded ref).
  assert.match(
    panel,
    /const prevAttachGateOpenRef = useRef\(attachGateOpen\);/,
    "gate-edge ref is seeded to the initial gate",
  );
  assert.match(
    panel,
    /const prevInteractiveTtydRef = useRef\(effectiveInteractiveTtyd\);/,
    "ttyd mode ref is seeded to the initial effective ttyd toggle",
  );
  assert.match(
    panel,
    /if\s*\(\s*prevAttachGateOpenRef\.current !== attachGateOpen \|\|\s*prevInteractiveTtydRef\.current !== effectiveInteractiveTtyd\s*\)\s*\{[\s\S]{0,450}?setAttachScope\(\(scope\) => \(\{ address: selectedAddress, generation: scope\.generation \+ 1 \}\)\);\s*\}/,
    "every gate or ttyd edge resets connecting state and bumps attach scope generation",
  );
});

test("R3 P2-1/P2-2: console resets observeLive on panel absence and uses the 768px md breakpoint", () => {
  const viewUrl = new URL("../src/components/agents/AgentsConsoleView.tsx", import.meta.url);
  const view = readFileSync(viewUrl, "utf8");
  assert.match(
    view,
    /const DESKTOP_VIEWPORT_QUERY = "\(min-width: 768px\)";/,
    "desktop/tablet viewport query is Tailwind md (min-width: 768px)",
  );
  assert.ok(!/min-width:\s*1024px/.test(view), "the stale 1024px gate is gone");
  // Transition-only true->false reset of observeLive when the panel is not
  // rendered (null selection or a terminal snapshot gate).
  assert.match(
    view,
    /const agentScreenPanelRendered =\s*selectedAddress !== null &&\s*scopedSnapshotState\.kind !== "forbidden_external" &&\s*scopedSnapshotState\.kind !== "unauthorized" &&\s*scopedSnapshotState\.kind !== "not_found";/,
    "panel-presence predicate matches the render branch",
  );
  assert.match(
    view,
    /const prevPanelRenderedRef = useRef\(agentScreenPanelRendered\);\s*useEffect\(\(\) => \{\s*if \(prevPanelRenderedRef\.current && !agentScreenPanelRendered\) \{\s*setObserveLive\(false\);\s*\}\s*prevPanelRenderedRef\.current = agentScreenPanelRendered;\s*\}, \[agentScreenPanelRendered\]\);/,
    "observeLive resets only on a true->false panel-presence transition",
  );
});

test("shared Terminal/Panel sizing helpers estimate columns, clamp widths, and degrade safely without DOM canvas", () => {
  assert.equal(estimateTextCols(""), 80);
  assert.equal(estimateTextCols("short line\n"), 40);
  assert.equal(estimateTextCols("x".repeat(95) + "\ny"), 95);
  assert.equal(estimateTextCols("中文测试".repeat(25)), 200);
  assert.equal(estimateTextCols("🎉".repeat(30)), 60);
  assert.equal(estimateTextCols("z".repeat(400)), 240);

  assert.equal(measureContentWidthPx({ clientWidth: 0 }), null);
  assert.equal(measureContentWidthPx({}), null);
  assert.equal(measureContentWidthPx({ clientWidth: 360 }, 24), 336);
  assert.equal(measureCharAdvanceRatio(), MONO_CHAR_ADVANCE_RATIO);
});

test("PR #485 CR: observe host permits vertical scrolling to bottom rows without resizing PTY", () => {
  const cssUrl = new URL("../src/styles/spawn.css", import.meta.url);
  const css = readFileSync(cssUrl, "utf8");
  const baseRule = css.match(/\.agent-observe-host\s*\{([\s\S]*?)\}/);
  assert.ok(baseRule, ".agent-observe-host rule exists");
  assert.match(baseRule[1], /overflow-x:\s*auto/);
  assert.match(baseRule[1], /overflow-y:\s*auto/);

  const xtermRule = css.match(/\.agent-observe-host\s+\.xterm\s*\{([\s\S]*?)\}/);
  assert.ok(xtermRule, ".agent-observe-host .xterm rule exists");
  assert.match(xtermRule[1], /min-height:\s*100%/);
  assert.match(xtermRule[1], /height:\s*auto/);
});

test("AgentsConsoleView initializes selectedSummary/selectedFullPty before queue polling and skips /queue for observe-only carriers", () => {
  const viewUrl = new URL("../src/components/agents/AgentsConsoleView.tsx", import.meta.url);
  const view = readFileSync(viewUrl, "utf8");
  const summaryIdx = view.indexOf("const selectedSummary = useMemo(");
  const fullPtyIdx = view.indexOf("const selectedFullPty =");
  const allowedIdx = view.indexOf("const queuePollAllowed = selectedSummary !== null && selectedFullPty;");
  const unsupportedIdx = view.indexOf("const queueUnsupportedExternal = selectedSummary !== null && !selectedFullPty;");
  const queueEffectIdx = view.indexOf("// Persistent queue polling");
  const eventsPollIdx = view.indexOf("await refreshEventsOnce(selectedAddress");

  assert.ok(summaryIdx > 0 && fullPtyIdx > summaryIdx);
  assert.ok(allowedIdx > fullPtyIdx, "queuePollAllowed follows selectedFullPty (no TDZ)");
  assert.ok(unsupportedIdx > fullPtyIdx, "queueUnsupportedExternal follows selectedFullPty (no TDZ)");
  assert.ok(queueEffectIdx > unsupportedIdx, "queue polling effect runs after queuePollAllowed declaration");
  assert.ok(eventsPollIdx > 0 && eventsPollIdx < summaryIdx, "events polling effect remains active for all carriers");

  const queueEffectBlock = view.slice(queueEffectIdx, queueEffectIdx + 420);
  assert.match(queueEffectBlock, /if\s*\(!selectedAddress\s*\|\|\s*!queuePollAllowed\)/);
  assert.match(queueEffectBlock, /if\s*\(selectedAddress\s*&&\s*queueUnsupportedExternal\)/);
});
