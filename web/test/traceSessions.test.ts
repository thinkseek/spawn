// Trace, session window, causal trace, session stream, stream find, side chat, selection placement, noise, and picker contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as T from "../src/trace.ts";
import * as TW from "../src/traceWindow.ts";
import * as C from "../src/causalTrace.ts";
import * as SS from "../src/sessionStream.ts";
import * as SW from "../src/sessionWindow.ts";
import * as ST from "../src/sessionSteps.ts";
import * as SF from "../src/streamFind.ts";
import * as SC from "../src/sideChat.ts";
import * as TN from "../src/timelineNoise.ts";
import * as SP from "../src/sessionPicker.ts";
import * as EF from "../src/executionFacts.ts";
import { selectionPillAt } from "../src/components/trace/selectionPlacement.ts";

test("trace derivation, spans, runs and row text", () => {
  const trace = T.deriveTrace([], 10_000);
  assert.deepEqual(trace.spans, []);
  assert.equal(T.spanEnd({ start: 100, end: null } as never, 500), 500);
  assert.equal(T.spanEnd({ start: 100, end: 250 } as never, 500), 250);
  assert.equal(T.chainOf(trace, "missing").size, 0);
  assert.deepEqual(T.visibleSpans(trace, new Set()), []);
  assert.deepEqual(T.foldRuns([], new Set()), []);
  assert.deepEqual(T.recentToolRows([], 10_000), []);
  const text = T.rowText({ kind: "tool", label: "rg", start: 0, end: 10 } as never, trace, "en");
  assert.ok(text.length > 0);
});

test("traceWindow counts, folding and execution fit", () => {
  assert.equal(TW.TRACE_MIN_GAP_MS, 600_000);
  assert.equal(TW.BREAK_PX, 24);
  assert.equal(TW.spanCounts({ spans: [{ end: null }, { end: 1 }] } as never), "1 running · 1 done");
  assert.equal(TW.spanCounts({ spans: [{ end: null }, { end: 1 }] } as never, "zh"), "1 运行中 · 1 已完成");
  const trace = T.deriveTrace([], 10_000);
  const fold = TW.traceFold(trace, 10_000);
  assert.ok(fold.breaks.length === 0);
  assert.equal(TW.fitExecution(trace, null), null);
  const win = TW.runWindow({ id: "r1", start: 1000, end: 2000 } as never, fold, 2000);
  assert.equal(win.mode, "fixed");
});

test("causal vocabulary and task detail chain", () => {
  assert.ok(C.CAUSAL_STAGE_ORDER.length >= 4);
  assert.equal(C.CAUSAL_EXCERPT_PREVIEW_CHARS, 280);
  assert.equal(C.CAUSAL_EXCERPT_EXPANDED_CHARS, 6000);
  for (const k of Object.keys(C.CAUSAL_STATUS_WORDS)) {
    assert.ok(C.CAUSAL_STATUS_WORDS[k as keyof typeof C.CAUSAL_STATUS_WORDS].en.length > 0);
  }
  const chain = C.chainFromTaskDetail({ id: 1, title: "Fix", state: "running", gates: [] } as never);
  assert.ok(Array.isArray(chain.nodes));
  assert.equal(C.classifyCausalStatus({ gateVerdicts: ["rejected"] }), "main_red");
  assert.equal(C.classifyCausalStatus({ gateVerdicts: ["rejected", "accepted"] }), "flaky");
  assert.equal(C.classifyCausalStatus({ gateVerdicts: ["blocked"] }), "holding");
  assert.equal(C.classifyCausalStatus({ taskState: "landed" }), "owner_judged");
  assert.equal("chainFromAlertAction" in C, false);
});

test("session window merge, joinTail and hasEarlier", () => {
  assert.equal(SW.PAGE_EVENTS, 300);
  assert.equal(SW.MAX_PAGES, 8);
  const merged = SW.mergeEvents([{ id: 1, ts: 1 }] as never, [{ id: 2, ts: 2 }, { id: 1, ts: 1 }] as never);
  assert.ok(Array.isArray(merged) && merged.length >= 1);
  const tail = { events: [], after: 10, through: 20, truncated: false } as never;
  assert.deepEqual(SW.joinTail(null, tail), tail);
  assert.equal(SW.hasEarlier({ after: 5, through: 10, events: [] } as never), true);
  assert.equal(SW.hasEarlier({ after: 0, through: 10, events: [] } as never), false);
});

test("session steps window bound and stream builder/filter", () => {
  assert.equal(ST.STEP_WINDOW_DEFAULT, 40);
  const steps = Array.from({ length: 100 }, (_, i) => ({ id: i }));
  const bound = ST.boundStepWindow(steps as never, 40);
  assert.equal(bound.shown.length, 40);
  assert.equal(bound.hiddenCount, 60);
  assert.equal(SS.SLOW_STEP_MS, 30_000);
  const stream = SS.buildSessionStream([], 10_000);
  assert.deepEqual(stream.turns, []);
  assert.deepEqual(SS.filterStreamSteps([], "all"), []);
});

test("stream find navigation, search and minimap marks", () => {
  assert.equal(SF.stepMatch(0, 3, 1), 1);
  assert.equal(SF.stepMatch(2, 3, 1), 0, "wrap");
  assert.equal(SF.stepMatch(2, 3, -1), 1);
  assert.equal(SF.centeredScrollTop(100, 20, 60, 300), 80);
  assert.equal(SF.promptFindKey("t1"), "prompt:t1");
  assert.deepEqual(SF.findInStream([], "needle", "all"), []);
  assert.deepEqual(SF.minimapMarks([], [], 0), []);
});

test("side chat lifecycle, context, prompts and quote store", () => {
  assert.equal(SC.SIDE_CHAT_MAX_TURNS, 4);
  assert.equal(SC.SIDE_CHAT_CLOSED.kind, "discarded");
  const opened = SC.sideChatStep(SC.SIDE_CHAT_CLOSED, { kind: "open", quote: "hi" } as never);
  assert.notEqual(opened.kind, "discarded");
  assert.equal(SC.sideChatContext([]), "");
  assert.ok(SC.seededQuestion("check this").includes("check this"));
  assert.ok(SC.composerQuote("answer line").includes("answer line"));
  const map = new Map<string, string>();
  const store = {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => { map.set(k, v); },
    removeItem: (k: string) => { map.delete(k); },
  };
  SC.stashComposerQuote(store as never, "s1", "hello");
  assert.equal(SC.takeComposerQuote(store as never, "s1"), "hello");
});

test("timeline noise rows, session picker and execution facts", () => {
  assert.deepEqual([...TN.TOOL_NOISE_MODES], ["show_all", "hide_successful", "hide_all", "zen"]);
  assert.deepEqual(TN.noiseRows([], "show_all", ""), []);
  assert.deepEqual(SP.pickerEntries([], () => null), []);
  assert.deepEqual(SP.filterSessions([], ""), { shown: [], total: 0 });
  const exec = { engine: "codex", model: "gpt-5", started_at_ms: 1000, ended_at_ms: 2000 } as never;
  assert.ok(EF.executionLine(exec, 3000, "en").length >= 1);
  assert.ok(EF.executionFields(exec, 3000, "en").length >= 1);
});

test("selection pill placement above, below flip, edge clamping, and zero-size selections", () => {
  // Centered above the selection when there is headroom above the top edge.
  assert.deepEqual(selectionPillAt({ top: 300, bottom: 320, left: 400, width: 200 }, 1280), {
    top: 292,
    left: 500,
    below: false,
  });
  // Exact threshold (top === 48) stays above.
  assert.deepEqual(selectionPillAt({ top: 48, bottom: 68, left: 400, width: 100 }, 1280), {
    top: 40,
    left: 450,
    below: false,
  });

  // Flips below when closer than 48px to the top edge or scrolled above viewport.
  assert.deepEqual(selectionPillAt({ top: 20, bottom: 40, left: 400, width: 100 }, 1280), {
    top: 48,
    left: 450,
    below: true,
  });
  assert.deepEqual(selectionPillAt({ top: 47, bottom: 67, left: 400, width: 100 }, 1280), {
    top: 75,
    left: 450,
    below: true,
  });
  assert.deepEqual(selectionPillAt({ top: -10, bottom: 12, left: 400, width: 100 }, 1280), {
    top: 20,
    left: 450,
    below: true,
  });

  // Clamps horizontally inside [120, viewportWidth - 120] at both viewport edges.
  assert.deepEqual(selectionPillAt({ top: 300, bottom: 320, left: 0, width: 10 }, 1280), {
    top: 292,
    left: 120,
    below: false,
  });
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: -50, width: 20 }, 1280).left, 120);
  assert.deepEqual(selectionPillAt({ top: 300, bottom: 320, left: 1250, width: 20 }, 1280), {
    top: 292,
    left: 1160,
    below: false,
  });
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 1400, width: 40 }, 1280).left, 1160);

  // Narrow viewports clamp safely to the 120px left floor.
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 300, width: 40 }, 200).left, 120);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 0, width: 10 }, 200).left, 120);
  assert.equal(selectionPillAt({ top: 300, bottom: 320, left: 200, width: 40 }, 240).left, 120);

  // Zero-size selections (collapsed/empty DOMRects) do not produce NaN and clamp normally.
  assert.deepEqual(selectionPillAt({ top: 0, bottom: 0, left: 0, width: 0 }, 1280), {
    top: 8,
    left: 120,
    below: true,
  });
  assert.deepEqual(selectionPillAt({ top: 200, bottom: 200, left: 500, width: 0 }, 1280), {
    top: 192,
    left: 500,
    below: false,
  });
  assert.deepEqual(selectionPillAt({ top: 200, bottom: 200, left: 1280, width: 0 }, 1280), {
    top: 192,
    left: 1160,
    below: false,
  });
});
