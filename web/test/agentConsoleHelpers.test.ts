// Unit tests for the R2 observe-surface pure helpers (Issue #452 PR 2B,
// Fix Brief R2 P1-2/P1-4/P1-7): the strictly passive copy-key predicate,
// the half-step fit font math, and the poll-cadence constants.
//
// Run: `node --test web/test/agentConsoleHelpers.test.ts` (Node 22 type
// stripping). agentConsoleHelpers.ts imports the JSX `../ui` module, so the
// resolve/load hooks of harness/tsxLoader.ts make `.tsx` loadable without
// adding anything to web/package.json.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

const {
  FIT_FONT_MAX_PX,
  FIT_FONT_MIN_PX,
  MONO_CHAR_ADVANCE_RATIO,
  SNAPSHOT_POLL_LIVE_MS,
  SNAPSHOT_POLL_MS,
  INTERACTIVE_FONT_SIZE_PX,
  INTERACTIVE_FONT_MIN_PX,
  QUICK_INPUT_KEYS,
  quickKeyTitle,
  attachModeBadgeLabel,
  computeInteractiveGrid,
  estimateTextCols,
  fitScreenFontSize,
  interactiveKeyAction,
  measureCharAdvanceRatio,
  measureContentWidthPx,
  observePassiveKey,
  shouldUseInteractiveAttach,
  isObserveOnlyTerminal,
  isSnapshotVisuallyBlank,
  stripTerminalMachine,
  terminalCarrierLabel,
  terminalSidebarRow,
  terminalInputMode,
  isScrolledNearBottom,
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
// Native interactive upgrade source contract: the viewport builds xterm in
// two modes — observe stays strictly passive (disableStdin + return false),
// interactive enables stdin/blink, forwards onData to the controller and
// uses the smart copy-vs-interrupt key rule with native passthrough.
// ---------------------------------------------------------------------------

test("AgentObserveViewport wires mode-aware stdin, key handling and onData forwarding", () => {
  const viewportUrl = new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url);
  const source = readFileSync(viewportUrl, "utf8");

  // The Terminal options are mode-driven: observe locks stdin (historical
  // behavior); interactive opens it with a blinking cursor.
  assert.match(source, /disableStdin:\s*!opts\.interactive/, "disableStdin follows the session mode");
  assert.match(source, /cursorBlink:\s*opts\.interactive/, "cursorBlink is enabled only in interactive mode");

  // The custom handler consults BOTH pure predicates with the live selection.
  assert.match(
    source,
    /term\.attachCustomKeyEventHandler\(\(event:\s*KeyboardEvent\)\s*=>\s*\{/,
    "a custom key event handler is attached",
  );
  assert.ok(
    /interactiveKeyAction\(event,\s*term\.hasSelection\(\)\)/.test(source),
    "interactive branch uses interactiveKeyAction with the live selection",
  );
  assert.ok(
    /observePassiveKey\(event,\s*term\.hasSelection\(\)\)/.test(source),
    "observe branch still consults observePassiveKey with the live selection",
  );

  // Interactive copy chord: best-effort clipboard mirror then return false so
  // xterm never maps Ctrl+C-with-selection to \x03.
  const copyBranch = source.match(/if \(action === "copy-selection"\) \{([\s\S]*?)\n\s*\}\n\s*\/\/ Passthrough/);
  assert.ok(copyBranch, "copy-selection branch exists");
  assert.ok(/copyText\(selected\)/.test(copyBranch[1]), "copy branch mirrors the selection to the clipboard");
  assert.ok(/return false;/.test(copyBranch[1]), "copy branch suppresses xterm key mapping");

  // The passthrough arm returns true (native xterm mapping -> onData), and
  // the observe arm keeps its unconditional return false.
  assert.match(source, /\/\/ Passthrough:[\s\S]*?return true;/, "non-copy interactive keys return true for native mapping");
  const observeTail = source.match(/if \(observePassiveKey\(event,\s*term\.hasSelection\(\)\)\) \{[\s\S]*?\}\n\s*return false;\s*\}\);/);
  assert.ok(observeTail, "the observe handler block ends with an unconditional return false");

  // Native typed data is forwarded to the controller ONLY for interactive
  // sessions (the controller additionally self-gates on live mode).
  assert.match(
    source,
    /if \(opts\.interactive\) \{[\s\S]*?term\.onData\(\(data\) => \{\s*if \(!disposed\) inputWriter\.sendInput\(data\);\s*\}\);/,
    "interactive term.onData forwards raw bytes through the chunked input writer",
  );

  // Full-viewport grid plumbing: 80ms debounce, computeInteractiveGrid and
  // sendResize on change; click focuses the term.
  assert.match(source, /GRID_RESIZE_DEBOUNCE_MS = 80/, "grid resize debounce is ~80ms");
  assert.ok(/new ResizeObserver\(/.test(source), "a ResizeObserver drives grid recompute");
  assert.ok(/controller\?\.sendResize\(grid\.cols, grid\.rows\)/.test(source), "applied grid changes are pushed as resize frames");
  assert.ok(/host\.addEventListener\("click", focusActiveTerm\)/.test(source), "click focuses xterm");

  // The controller is started with the requested interactive mode + boot grid.
  assert.match(
    source,
    /controller\.start\(address, interactive\s*\?\s*\{ mode: "interactive", cols: bootGrid\?\.cols \?\? INITIAL_COLS, rows: bootGrid\?\.rows \?\? INITIAL_ROWS \}\s*:\s*undefined\)/,
    "start requests interactive mode with the computed boot grid",
  );
});

// ---------------------------------------------------------------------------
// Native interactive attach & simplified screen chrome wiring
// ---------------------------------------------------------------------------

test("AgentScreenPanel removes Direct-Kbd/mode/width toggles and enables native interactive attach", () => {
  const panelUrl = new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url);
  const source = readFileSync(panelUrl, "utf8");
  for (const removed of [
    "data-direct-kbd-toggle",
    "data-direct-kbd-snapshot-hint",
    "data-observe-mode",
    "data-attach-fallback-snapshot",
    'data-radio-value="one-to-one"',
  ]) {
    assert.ok(!source.includes(removed), `AgentScreenPanel removes ${removed}`);
  }
  assert.match(source, /<AgentObserveViewport[\s\S]*?interactive=\{interactiveAttach\}[\s\S]*?controllerRef=\{attachControllerRef\}/);
  assert.match(source, /<QuickKeyBar[\s\S]*?controllerRef=\{attachControllerRef\}/);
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

test("jump-to-bottom pill is clickable through the observe layer and follows both scroll channels", () => {
  const viewport = readFileSync(
    new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url),
    "utf8",
  );
  // `.agent-observe-layer` is pointer-events:none; the pill must opt back in.
  assert.match(viewport, /data-terminal-jump=\{follow\}[\s\S]*?className=\{cx\(\s*"pointer-events-auto /);
  assert.match(viewport, /const atBottom = viewportY >= baseY && hostPinned;/);
  assert.match(viewport, /hostPinned = isScrolledNearBottom\(host\);\s*syncFollowFromViewport\(activeSession, false\);/);
  assert.match(viewport, /scrollToBottom\(\);\s*host\.scrollTop = host\.scrollHeight;/);
});

test("R3 P1: data-xterm-live is funneled strictly from controller state and the CSS hides the drop edge", () => {
  const viewportUrl = new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url);
  const viewport = readFileSync(viewportUrl, "utf8");
  // The single emitState funnel writes the attr from the ADT kind before
  // forwarding the state; no other path may leave a stale "1".
  assert.match(
    viewport,
    /const emitState = \(state: AttachConnectionState\): void => \{\s*if \(disposed\) return;\s*host\.dataset\.xtermLive = state\.kind === "live" \? "1" : "0";\s*if \(state\.kind !== "live"\) setFollowState\("bottom"\);\s*onStateChangeRef\.current\?\.\(state\);\s*\};/,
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
    /\{xtermGateOpen &&\s*\(effectiveAttach\.kind === "connecting" \|\|\s*effectiveAttach\.kind === "live" \|\|\s*effectiveAttach\.kind === "reconnecting"\) && \(/,
    "observe layer mounts only for connecting/live/reconnecting when xtermGateOpen",
  );
  // The gate predicate auto-connects live whenever not exited, visible, and not showing structured activity.
  assert.match(
    panel,
    /const attachGateOpen = !capabilities\.terminalExited && observeVisible;/,
    "attachGateOpen is the base visibility predicate",
  );
  assert.match(
    panel,
    /const xtermGateOpen = attachGateOpen && !showActivityView;/,
    "xtermGateOpen folds blank-PTY activity view into the xterm gate",
  );
  // Retry renders strictly on fallback && canRetry.
  assert.match(
    panel,
    /xtermGateOpen && effectiveAttach\.kind === "fallback" && effectiveAttach\.canRetry && \(/,
    "toolbar Retry renders only on fallback && canRetry",
  );
  assert.ok(
    !/data-attach-state=\{attachState\.kind\}/.test(panel),
    "badge never reads raw attachState.kind",
  );
  // Gate edges clear state and bump the scoped generation (render-phase
  // adjusted-state pattern with a seeded ref).
  assert.match(
    panel,
    /const prevAttachGateOpenRef = useRef\(xtermGateOpen\);/,
    "gate-edge ref is seeded to the initial xterm gate",
  );
  assert.match(
    panel,
    /if \(prevAttachGateOpenRef\.current !== xtermGateOpen\) \{[\s\S]{0,400}?setAttachScope\(\(scope\) => \(\{ address: selectedAddress, generation: scope\.generation \+ 1 \}\)\);\s*\}/,
    "every gate edge resets connecting state and bumps attach scope generation",
  );
});

test("R3 P2-1/P2-2: console resets attachLive on panel absence and uses the 768px md breakpoint", () => {
  const viewUrl = new URL("../src/components/agents/AgentsConsoleView.tsx", import.meta.url);
  const view = readFileSync(viewUrl, "utf8");
  assert.match(
    view,
    /const DESKTOP_VIEWPORT_QUERY = "\(min-width: 768px\)";/,
    "desktop/tablet viewport query is Tailwind md (min-width: 768px)",
  );
  assert.ok(!/min-width:\s*1024px/.test(view), "the stale 1024px gate is gone");
  // Transition-only true->false reset of attachLive when the panel is not
  // rendered (null selection or a terminal snapshot gate).
  assert.match(
    view,
    /const agentScreenPanelRendered =\s*selectedAddress !== null &&\s*scopedSnapshotState\.kind !== "forbidden_external" &&\s*scopedSnapshotState\.kind !== "unauthorized" &&\s*scopedSnapshotState\.kind !== "not_found";/,
    "panel-presence predicate matches the render branch",
  );
  assert.match(
    view,
    /const prevPanelRenderedRef = useRef\(agentScreenPanelRendered\);\s*useEffect\(\(\) => \{\s*if \(prevPanelRenderedRef\.current && !agentScreenPanelRendered\) \{\s*setAttachLive\(false\);\s*\}\s*prevPanelRenderedRef\.current = agentScreenPanelRendered;\s*\}, \[agentScreenPanelRendered\]\);/,
    "attachLive resets only on a true->false panel-presence transition",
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

test("observe-only carrier detection and UI queue guard", () => {
  const muxTerm = {
    address: "n1/mux-p3",
    labels: { "spawn.carrier": "multiplexer" },
  } as never;
  const procTerm = {
    address: "n1/proc-77",
    labels: { "spawn.carrier": "process", "spawn.control": "observe_only" },
  } as never;
  const herdrTerm = { address: "n1/t1", labels: {} } as never;

  assert.equal(isObserveOnlyTerminal(muxTerm), false);
  assert.equal(isObserveOnlyTerminal(procTerm), true);
  assert.equal(isObserveOnlyTerminal(herdrTerm), false);
  assert.equal(isObserveOnlyTerminal(null), false);
  assert.equal(terminalCarrierLabel(muxTerm, "en"), "external-pty");
  assert.equal(terminalCarrierLabel(procTerm, "zh"), "进程");
  assert.equal(terminalCarrierLabel(herdrTerm, "en"), null);

  const view = readFileSync(
    new URL("../src/components/agents/AgentsConsoleView.tsx", import.meta.url),
    "utf8",
  );
  const idxSummary = view.indexOf("const selectedSummary = useMemo(");
  const idxObs = view.indexOf("const selectedObserveOnly = isObserveOnlyTerminal(selectedSummary)");
  const idxQueueEffect = view.indexOf("if (!selectedAddress || selectedObserveOnly)");
  assert.ok(idxSummary > 0 && idxObs > idxSummary, "selectedObserveOnly must follow selectedSummary (no TDZ)");
  assert.ok(idxQueueEffect > idxObs, "queue polling effect suppresses observe-only after selectedObserveOnly");
});

// ---------------------------------------------------------------------------
// Native ttyd-style interactive surface (native-terminal feature):
// full-viewport grid math, smart Ctrl+C action, mode eligibility, badges and
// the mobile quick-key chord table.
// ---------------------------------------------------------------------------

test("computeInteractiveGrid fills the host at 14px and clamps to wire bounds", () => {
  // 1280x800 host, default 0.6 advance / 1.25 line-height, no padding:
  // cell = 8.4 x 17.5 px -> floor(1280/8.4)=152 cols, floor(800/17.5)=45 rows.
  const grid = computeInteractiveGrid({ widthPx: 1280, heightPx: 800 });
  assert.equal(grid.fontSize, INTERACTIVE_FONT_SIZE_PX);
  assert.equal(grid.cellWidthPx, 14 * MONO_CHAR_ADVANCE_RATIO);
  assert.equal(grid.cellHeightPx, 14 * 1.25);
  assert.equal(grid.cols, 152);
  assert.equal(grid.rows, 45);
  // Result is always inside the Rust parser bounds.
  assert.ok(grid.cols >= 2 && grid.cols <= 500);
  assert.ok(grid.rows >= 2 && grid.rows <= 200);

  // Huge viewport clamps to the protocol maxima instead of emitting a grid
  // the server parser would reject.
  const huge = computeInteractiveGrid({ widthPx: 20_000, heightPx: 20_000 });
  assert.equal(huge.cols, 500);
  assert.equal(huge.rows, 200);

  // Tiny host: at 14px the 0.6-advance cell is 8.4px wide, so a 16px host
  // yields only 1 column; the font steps down to the 13px floor (7.8px cell)
  // and the grid meets the protocol minimum of 2 columns.
  const tiny = computeInteractiveGrid({ widthPx: 16, heightPx: 40 });
  assert.equal(tiny.fontSize, INTERACTIVE_FONT_MIN_PX);
  assert.ok(tiny.cols >= 2, `tiny cols ${tiny.cols}`);
  assert.ok(tiny.rows >= 2, `tiny rows ${tiny.rows}`);

  // Padding is reserved before the cell division.
  const padded = computeInteractiveGrid({ widthPx: 1000, heightPx: 700, paddingX: 28, paddingY: 16 });
  const raw = computeInteractiveGrid({ widthPx: 972, heightPx: 684 });
  assert.deepEqual({ cols: padded.cols, rows: padded.rows, fontSize: padded.fontSize }, {
    cols: raw.cols,
    rows: raw.rows,
    fontSize: raw.fontSize,
  });

  // Invalid measurements never produce NaN/Infinity or out-of-bounds grids;
  // a degenerate axis clamps to the protocol minimum while the healthy axis
  // keeps its real computed size.
  for (const bad of [
    { widthPx: Number.NaN, heightPx: 800 },
    { widthPx: 1280, heightPx: Number.POSITIVE_INFINITY },
    { widthPx: -50, heightPx: -50 },
  ]) {
    const g = computeInteractiveGrid(bad);
    assert.ok(Number.isInteger(g.cols) && g.cols >= 2 && g.cols <= 500, `cols in bounds for ${JSON.stringify(bad)}: ${g.cols}`);
    assert.ok(Number.isInteger(g.rows) && g.rows >= 2 && g.rows <= 200, `rows in bounds for ${JSON.stringify(bad)}: ${g.rows}`);
    assert.ok(Number.isFinite(g.cellWidthPx) && Number.isFinite(g.cellHeightPx));
  }
  const fullyDegenerate = computeInteractiveGrid({ widthPx: 0, heightPx: 0 });
  assert.equal(fullyDegenerate.cols, 2);
  assert.equal(fullyDegenerate.rows, 2);

  // An explicit out-of-band font size is ignored (only the 13..=14 band).
  const forced = computeInteractiveGrid({ widthPx: 1280, heightPx: 800, fontSize: 99 });
  assert.equal(forced.fontSize, 14);
});

test("interactiveKeyAction copies selection on Ctrl/Cmd+C and passes everything else through", () => {
  const copyEvents = [
    { key: "c", ctrlKey: true },
    { key: "C", ctrlKey: true },
    { key: "c", metaKey: true },
    { key: "C", metaKey: true },
    { key: "Insert", ctrlKey: true },
    { key: "Insert", metaKey: true },
  ];
  for (const event of copyEvents) {
    assert.equal(
      interactiveKeyAction(event as never, true),
      "copy-selection",
      `selection copy chord must be intercepted: ${JSON.stringify(event)}`,
    );
  }
  // Alt-modified copy is not hijacked (AltGr / menu chords).
  assert.equal(interactiveKeyAction({ key: "c", ctrlKey: true, altKey: true } as never, true), "passthrough");

  // Without a selection Ctrl+C must reach xterm as native \x03 (SIGINT).
  assert.equal(interactiveKeyAction({ key: "c", ctrlKey: true } as never, false), "passthrough");
  assert.equal(interactiveKeyAction({ key: "C", metaKey: true } as never, false), "passthrough");

  // All other keys always pass through natively, selection or not: arrows,
  // Tab, Esc, Enter, paste (Ctrl+V / Cmd+V), IME composition.
  const passthrough = [
    { key: "v", ctrlKey: true },
    { key: "V", metaKey: true },
    { key: "Insert", shiftKey: true },
    { key: "ArrowUp" },
    { key: "ArrowDown", ctrlKey: true },
    { key: "Tab" },
    { key: "Escape" },
    { key: "Enter" },
    { key: "a", ctrlKey: true },
    { key: "x", ctrlKey: true },
    { key: "Process" },
  ];
  for (const event of passthrough) {
    assert.equal(
      interactiveKeyAction(event as never, true),
      "passthrough",
      `non-copy key must pass through: ${JSON.stringify(event)}`,
    );
    assert.equal(
      interactiveKeyAction(event as never, false),
      "passthrough",
      `non-copy key must pass through without selection: ${JSON.stringify(event)}`,
    );
  }
});

test("shouldUseInteractiveAttach requires a mutating role and a controllable carrier", () => {
  assert.equal(shouldUseInteractiveAttach(true, false), true, "operator + herdr/tmux carrier -> interactive");
  assert.equal(shouldUseInteractiveAttach(false, false), false, "viewer -> read-only");
  assert.equal(shouldUseInteractiveAttach(true, true), false, "operator + observe_only bare proc -> read-only");
  assert.equal(shouldUseInteractiveAttach(false, true), false, "viewer + observe_only -> read-only");
});

test("attachModeBadgeLabel is bilingual and QUICK_INPUT_KEYS carry the exact chord bytes", () => {
  assert.equal(attachModeBadgeLabel(true, "zh"), "实时交互");
  assert.equal(attachModeBadgeLabel(true, "en"), "Interactive");
  assert.equal(attachModeBadgeLabel(false, "zh"), "只读观察");
  assert.equal(attachModeBadgeLabel(false, "en"), "Read-only");

  const byId = new Map(QUICK_INPUT_KEYS.map((key) => [key.id, key]));
  assert.equal(byId.get("ctrl-c")?.data, "\x03", "Ctrl+C -> ETX (SIGINT)");
  assert.equal(byId.get("esc")?.data, "\x1b", "Esc -> ESC");
  assert.equal(byId.get("tab")?.data, "\t", "Tab -> HT");
  assert.equal(byId.get("up")?.data, "\x1b[A", "Up -> CSI A");
  assert.equal(byId.get("down")?.data, "\x1b[B", "Down -> CSI B");
  assert.equal(byId.get("enter")?.data, "\r", "Enter -> CR (tty canonical)");
  // The mobile bar ships the six prescribed caps in chord order.
  assert.deepEqual(
    QUICK_INPUT_KEYS.map((key) => key.id),
    ["ctrl-c", "esc", "tab", "up", "down", "enter"],
  );
  for (const key of QUICK_INPUT_KEYS) {
    assert.ok(key.label.length > 0 && key.id.length > 0);
    // Every cap has a bilingual tooltip (the shared QuickKeyBar uses these
    // for title/aria-label in both AgentDetail and StandaloneTerminalView).
    assert.ok(quickKeyTitle(key.id, "zh").length > 0, `zh title for ${key.id}`);
    assert.ok(quickKeyTitle(key.id, "en").length > 0, `en title for ${key.id}`);
    assert.notEqual(
      quickKeyTitle(key.id, "zh"),
      quickKeyTitle(key.id, "en"),
      `bilingual title for ${key.id}`,
    );
  }
  // Unknown ids fall back to the id itself rather than crashing the bar.
  assert.equal(quickKeyTitle("nope", "en"), "nope");
});

test("Issue #551: AgentObserveViewport honors server-confirmed ready.mode and AgentScreenPanel preserves mobile screen height", () => {
  const viewportSource = readFileSync(
    new URL("../src/components/agents/AgentObserveViewport.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    viewportSource,
    /const confirmedInteractive = message\.mode === "interactive";\s*sessionInteractive = confirmedInteractive;/,
    "onReady updates sessionInteractive from server-confirmed message.mode",
  );
  assert.match(
    viewportSource,
    /if \(!confirmedInteractive\) \{\s*appliedGrid = null;\s*clearGridDebounce\(\);\s*\}/,
    "observe downgrade clears any pending interactive resize debounce",
  );
  assert.match(
    viewportSource,
    /if \(interactive && !confirmedInteractive\)/,
    "initial ready tears down optimistic interactive boot session when downgraded to observe",
  );
  assert.match(
    viewportSource,
    /if \(disposed \|\| !sessionInteractive\) return;\s*applyInteractiveGrid\(\);/,
    "ResizeObserver debounce checks confirmed sessionInteractive before resizing",
  );

  const panelSource = readFileSync(
    new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    panelSource,
    /<div className="relative min-h-\[200px\] flex-1 md:min-h-\[240px\]">/,
    "screen body keeps a non-zero min-height so mobile fallback notices never crush the snapshot underlay",
  );
});

test("terminalSidebarRow removes hostname noise, duplicate agent tokens, and live unknown status", () => {
  const base = {
    machine: null,
    title: "",
    argv: ["/bin/sh"],
    cwd: "",
    cols: 80,
    rows: 24,
    turn: 0,
    labels: {},
    state: { state: "live" as const, pid: 1001 },
    agent_status: "unknown" as const,
  };

  // Hostname-like name (`n199-016-196` on `n199`) falls back to `agentLabel` ("claude"),
  // machine & cwd appear once in `meta`, and live `unknown` pill is suppressed.
  const n199 = terminalSidebarRow(
    {
      ...base,
      address: "n199/t0",
      name: "n199-016-196",
      title: "n199-016-196",
      agent: "claude",
      cwd: "/home/tiger",
    },
    "zh",
  );
  assert.equal(n199.title, "claude");
  assert.deepEqual(n199.meta, ["n199", "/home/tiger"]);
  assert.equal(n199.status, null);
  assert.match(n199.tooltip, /n199\/t0 · 80×24 · T0/);

  // Same-name agent & terminal (`codex` with empty cwd) deduplicates `codex`
  // and keeps `shortAddress` so multiple processes on one host remain distinguishable.
  const desktopCodex = terminalSidebarRow(
    {
      ...base,
      address: "desktop/proc-4120",
      name: "codex",
      agent: "codex",
      cwd: "",
      labels: { "spawn.control": "observe_only" },
    },
    "zh",
  );
  assert.equal(desktopCodex.title, "codex");
  assert.deepEqual(desktopCodex.meta, ["desktop", "proc-4120"]);
  assert.equal(desktopCodex.status, null);

  // When `cwd` is present (`opencode` in `/tmp`), `meta` shows `[machine, cwd]` cleanly.
  const desktopOpenCode = terminalSidebarRow(
    {
      ...base,
      address: "desktop/proc-4121",
      name: "opencode",
      agent: "opencode",
      cwd: "/tmp",
      labels: { "spawn.control": "observe_only" },
    },
    "en",
  );
  assert.equal(desktopOpenCode.title, "opencode");
  assert.deepEqual(desktopOpenCode.meta, ["desktop", "/tmp"]);

  // Known live statuses (idle/working/blocked) and exited terminals still produce a status pill.
  const idleSpawn = terminalSidebarRow(
    {
      ...base,
      address: "orb/t31",
      name: "worker-t31",
      agent: "agent_supervisor",
      cwd: "/home/ckl",
      agent_status: "idle",
    },
    "zh",
  );
  assert.equal(idleSpawn.title, "worker-t31");
  assert.deepEqual(idleSpawn.meta, ["orb", "supervisor", "/home/ckl"]);
  assert.equal(idleSpawn.status?.label, "空闲");

  const exitedProc = terminalSidebarRow(
    {
      ...base,
      address: "mac24/proc-99",
      name: "claude",
      agent: "claude",
      cwd: "",
      state: { state: "exited", cause: { kind: "code", code: 1 } },
    },
    "zh",
  );
  assert.equal(exitedProc.status?.label, "已退出 (1)");
  assert.equal(stripTerminalMachine("orb/t31", "orb"), "t31");
  assert.equal(stripTerminalMachine("t1", null), "t1");
});

test("terminalInputMode: the reply box only when there is no live interactive terminal to type in", () => {
  const live = { closed: false, liveAddress: "orb/t1", interactiveAttach: true, attachState: "live" } as const;
  assert.deepEqual(terminalInputMode(live), { kind: "interactive" });
  for (const attachState of ["idle", "connecting", "reconnecting"] as const) {
    assert.deepEqual(terminalInputMode({ ...live, attachState }), { kind: "connecting" }, attachState);
  }
  const fallback = { kind: "fallback" };
  assert.deepEqual(terminalInputMode({ ...live, attachState: "fallback" }), fallback, "failed, disconnected or exited");
  assert.deepEqual(terminalInputMode({ ...live, liveAddress: null }), fallback, "no terminal");
  assert.deepEqual(terminalInputMode({ ...live, interactiveAttach: false }), fallback, "observe-only");
  assert.deepEqual(terminalInputMode({ ...live, closed: true }), fallback, "closed");
});

test("isScrolledNearBottom: within 32px of the bottom a terminal scroller follows new output", () => {
  assert.equal(isScrolledNearBottom({ scrollHeight: 1000, clientHeight: 200, scrollTop: 800 }), true, "at the bottom");
  assert.equal(isScrolledNearBottom({ scrollHeight: 1000, clientHeight: 200, scrollTop: 768 }), true, "inside the slack");
  assert.equal(isScrolledNearBottom({ scrollHeight: 1000, clientHeight: 200, scrollTop: 767 }), false, "scrolled up");
  assert.equal(isScrolledNearBottom({ scrollHeight: 100, clientHeight: 200, scrollTop: 0 }), true, "nothing to scroll");
});

test("isSnapshotVisuallyBlank identifies blank or whitespace-only snapshots", () => {
  assert.equal(isSnapshotVisuallyBlank(null), false);
  const base = {
    address: "n252/t60",
    cols: 80,
    rows: 24,
    live_state: { state: "live" as const, pid: 100 },
    title: "",
    fidelity: { fidelity: "plain_text_only" as const },
    plain_lines: [] as string[],
    agent: "agy",
    agent_status: "working" as const,
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: "g1",
  };
  assert.equal(isSnapshotVisuallyBlank(base), true);
  assert.equal(isSnapshotVisuallyBlank({ ...base, plain_lines: ["", "   ", "\t"] }), true);
  assert.equal(isSnapshotVisuallyBlank({ ...base, plain_lines: ["", "ready", ""] }), false);
});
