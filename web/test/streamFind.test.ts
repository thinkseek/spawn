import assert from "node:assert/strict";
import { test } from "node:test";

import type { StreamStep, StreamTurn } from "../src/sessionStream.ts";
import { STEP_WINDOW_DEFAULT } from "../src/sessionSteps.ts";
import { centeredScrollTop, findInStream, minimapMarks, promptFindKey, stepMatch } from "../src/streamFind.ts";

function step(id: string, title: string, extra: Partial<StreamStep> = {}): StreamStep {
  return {
    id,
    index: 1,
    kind: "shell",
    title,
    summary: null,
    body: null,
    startMs: 0,
    endMs: 0,
    durationMs: null,
    status: "ok",
    outcome: null,
    slow: false,
    repeatedCount: 1,
    repeatPattern: null,
    events: [],
    ...extra,
  };
}

function turn(n: number, steps: StreamStep[], extra: Partial<StreamTurn> = {}): StreamTurn {
  return {
    id: `t${n}`,
    turnNumber: n,
    executionId: null,
    startMs: n,
    endMs: null,
    durationMs: null,
    status: "ok",
    prompt: null,
    inputTokens: 0,
    outputTokens: 0,
    cacheReadTokens: 0,
    coarseOnly: false,
    steps,
    ...extra,
  };
}

test("find matches prompts and step title/summary/body across every turn, case-insensitively", () => {
  const turns = [
    turn(1, [step("a", "Bash", { summary: "cargo TEST" })], { prompt: "run the tests" }),
    turn(2, [step("b", "Read"), step("c", "Edit", { body: "fixed the Test" })]),
    // A far-away turn the virtual list would not have mounted.
    ...Array.from({ length: 50 }, (_, i) => turn(3 + i, [step(`x${i}`, "Read")])),
    turn(60, [step("z", "Bash", { summary: "npm test" })]),
  ];
  const matches = findInStream(turns, "  test ", "all");
  assert.deepEqual(
    matches.map((m) => [m.turnIndex, m.key]),
    [
      [0, promptFindKey("t1")],
      [0, "a"],
      [1, "c"],
      [52, "z"],
    ],
  );
  assert.equal(matches[0].stepId, null);
  assert.equal(matches[3].turnId, "t60");
  assert.deepEqual(findInStream(turns, "   ", "all"), []);
});

test("find honours the step filter and flags steps past the bounded window", () => {
  const many = Array.from({ length: STEP_WINDOW_DEFAULT + 2 }, (_, i) => step(`s${i}`, i === STEP_WINDOW_DEFAULT + 1 ? "needle" : "Read"));
  const turns = [turn(1, [step("ok", "needle"), step("bad", "needle", { status: "failed" })]), turn(2, many)];
  const all = findInStream(turns, "needle", "all");
  assert.deepEqual(all.map((m) => [m.key, m.needsShowAll]), [["ok", false], ["bad", false], [`s${STEP_WINDOW_DEFAULT + 1}`, true]]);
  assert.deepEqual(findInStream(turns, "needle", "issues").map((m) => m.key), ["bad"]);
});

test("stepMatch wraps both ways and starts from either end", () => {
  assert.equal(stepMatch(-1, 0, 1), -1);
  assert.equal(stepMatch(-1, 12, 1), 0);
  assert.equal(stepMatch(-1, 12, -1), 11);
  assert.equal(stepMatch(2, 12, 1), 3);
  assert.equal(stepMatch(11, 12, 1), 0);
  assert.equal(stepMatch(0, 12, -1), 11);
});

test("centeredScrollTop centres the element and clamps to the scroll range", () => {
  assert.equal(centeredScrollTop(1000, 40, 400, 5000), 820);
  assert.equal(centeredScrollTop(50, 40, 400, 5000), 0);
  assert.equal(centeredScrollTop(4900, 40, 400, 5000), 4600);
  // An element as tall as the viewport aligns to its top (turn jumps).
  assert.equal(centeredScrollTop(1234, 400, 400, 5000), 1234);
});

test("minimap marks are proportional to the layout and flag failed turns", () => {
  const turns = [
    turn(1, [step("a", "Read")]),
    turn(2, [step("b", "Bash", { status: "failed" }), step("c", "Bash", { status: "failed" })]),
    turn(3, [], { status: "failed" }),
  ];
  const marks = minimapMarks(turns, [0, 100, 300, 400], 400);
  assert.deepEqual(
    marks.map((m) => [m.topPct, m.heightPct, m.failed, m.failedSteps]),
    [
      [0, 25, false, 0],
      [25, 50, true, 2],
      [75, 25, true, 0],
    ],
  );
  assert.deepEqual(minimapMarks(turns, [0], 0), []);
});
