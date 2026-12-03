import { test } from "node:test";
import assert from "node:assert/strict";

import { STEP_WINDOW_DEFAULT, boundStepWindow } from "../src/sessionSteps.ts";

test("boundStepWindow returns the whole list when within the default cap", () => {
  const steps = Array.from({ length: STEP_WINDOW_DEFAULT }, (_, i) => ({ id: `s${i}` }));
  const window = boundStepWindow(steps);
  assert.equal(window.capped, false);
  assert.equal(window.hiddenCount, 0);
  assert.equal(window.shown.length, STEP_WINDOW_DEFAULT);
  assert.equal(window.shown, steps);
});

test("boundStepWindow caps a long turn to the first limit and counts the rest", () => {
  const steps = Array.from({ length: 137 }, (_, i) => i);
  const window = boundStepWindow(steps);
  assert.equal(window.capped, true);
  assert.equal(window.hiddenCount, 137 - STEP_WINDOW_DEFAULT);
  assert.deepEqual(window.shown, Array.from({ length: STEP_WINDOW_DEFAULT }, (_, i) => i));
  // The withheld suffix is exactly the continuation after the prefix.
  assert.deepEqual(
    [...window.shown, ...steps.slice(STEP_WINDOW_DEFAULT)],
    steps,
  );
});

test("boundStepWindow with an explicit limit uses that cap", () => {
  const steps = [1, 2, 3, 4, 5];
  const window = boundStepWindow(steps, 2);
  assert.equal(window.capped, true);
  assert.equal(window.hiddenCount, 3);
  assert.deepEqual(window.shown, [1, 2]);
});

test("boundStepWindow showAll reveals every step regardless of cap", () => {
  const steps = Array.from({ length: 500 }, (_, i) => i);
  const capped = boundStepWindow(steps, 40, false);
  assert.equal(capped.capped, true);
  const expanded = boundStepWindow(steps, 40, true);
  assert.equal(expanded.capped, false);
  assert.equal(expanded.hiddenCount, 0);
  assert.equal(expanded.shown.length, 500);
  assert.equal(expanded.shown, steps);
});

test("boundStepWindow handles empty and single-step lists", () => {
  const empty = boundStepWindow([], 40);
  assert.deepEqual(empty.shown, []);
  assert.equal(empty.hiddenCount, 0);
  assert.equal(empty.capped, false);

  const one = boundStepWindow(["only"], 1);
  assert.equal(one.capped, false);
  assert.deepEqual(one.shown, ["only"]);
});

test("boundStepWindow clamps invalid limits to the default cap", () => {
  const steps = Array.from({ length: STEP_WINDOW_DEFAULT + 5 }, (_, i) => i);
  for (const bad of [0, -3, Number.NaN, Number.POSITIVE_INFINITY, 1.5]) {
    const window = boundStepWindow(steps, bad);
    // 1.5 floors to 1 (valid positive after floor); the non-finite/<=0 fall
    // back to the default. Assert the invariant that the shown prefix plus
    // hidden count reconstructs the list and nothing is duplicated.
    assert.ok(window.shown.length >= 1);
    assert.equal(window.shown.length + window.hiddenCount, steps.length);
  }
  const zero = boundStepWindow(steps, 0);
  assert.equal(zero.shown.length, STEP_WINDOW_DEFAULT);
  const fractional = boundStepWindow(steps, 2.9);
  assert.equal(fractional.shown.length, 2);
  assert.equal(fractional.hiddenCount, steps.length - 2);
});

test("boundStepWindow does not mutate the input array", () => {
  const steps = [1, 2, 3, 4, 5, 6];
  const snapshot = [...steps];
  boundStepWindow(steps, 2);
  boundStepWindow(steps, 2, true);
  assert.deepEqual(steps, snapshot);
});
