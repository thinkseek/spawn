import { test } from "node:test";
import assert from "node:assert/strict";

import { triageKeyIntent } from "../src/keys.ts";
import type { TriagePress } from "../src/keys.ts";
import {
  ALERT_JUDGE_VERDICTS,
  initialTriageState,
  judgeCommand,
  shellQuoteArg,
  triageIntentAction,
  triagePressFromEvent,
  triageReducer,
  type TriageState,
} from "../src/triage.ts";

function press(overrides: Partial<TriagePress> = {}): TriagePress {
  return {
    key: "j",
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    repeat: false,
    inText: false,
    modal: false,
    armed: false,
    ...overrides,
  };
}

test("the CLI verdict vocabulary is exactly the Rust VERDICTS and w maps to false", () => {
  assert.deepEqual([...ALERT_JUDGE_VERDICTS], ["right", "false", "stale", "duplicate"]);
  assert.equal(judgeCommand("k:1", "right"), "spawn alert judge k:1 right");
  assert.equal(judgeCommand("k:1", "wrong"), "spawn alert judge k:1 false");
});

test("shellQuoteArg leaves safe alert keys unquoted and quotes the rest", () => {
  assert.equal(shellQuoteArg("command_failed:123"), "command_failed:123");
  assert.equal(shellQuoteArg("mission_halted:5:91"), "mission_halted:5:91");
  assert.equal(shellQuoteArg("disk_low:1793724858000"), "disk_low:1793724858000");
  assert.equal(shellQuoteArg("a b"), "'a b'");
  assert.equal(shellQuoteArg("a'b"), "'a'\\''b'");
  assert.equal(judgeCommand("a b", "right"), "spawn alert judge 'a b' right");
});

test("triageKeyIntent maps navigation, preview and arm keys", () => {
  assert.deepEqual(triageKeyIntent(press({ key: "j" })), { kind: "next" });
  assert.deepEqual(triageKeyIntent(press({ key: "J" })), { kind: "next" });
  assert.deepEqual(triageKeyIntent(press({ key: "k" })), { kind: "prev" });
  assert.deepEqual(triageKeyIntent(press({ key: "ArrowDown" })), { kind: "next" });
  assert.deepEqual(triageKeyIntent(press({ key: "ArrowUp" })), { kind: "prev" });
  for (const key of ["Enter", " ", "d", "D"]) {
    assert.deepEqual(triageKeyIntent(press({ key })), { kind: "togglePreview" }, key);
  }
  assert.deepEqual(triageKeyIntent(press({ key: "r" })), { kind: "armRight" });
  assert.deepEqual(triageKeyIntent(press({ key: "w" })), { kind: "armWrong" });
  assert.equal(triageKeyIntent(press({ key: "x" })), null);
  assert.equal(triageKeyIntent(press({ key: "Escape" })), null);
});

test("triageKeyIntent strictly ignores repeats, composition, modifiers, text and modal", () => {
  assert.equal(triageKeyIntent(press({ key: "j", repeat: true })), null);
  assert.equal(triageKeyIntent(press({ key: "j", isComposing: true })), null);
  assert.equal(triageKeyIntent(press({ key: "j", ctrlKey: true })), null);
  assert.equal(triageKeyIntent(press({ key: "j", altKey: true })), null);
  assert.equal(triageKeyIntent(press({ key: "j", metaKey: true })), null);
  assert.equal(triageKeyIntent(press({ key: "r", inText: true })), null);
  assert.equal(triageKeyIntent(press({ key: "Enter", inText: true })), null);
  assert.equal(triageKeyIntent(press({ key: "j", modal: true })), null);
  // Modifier combos that browsers reserve still do not reach triage.
  assert.equal(triageKeyIntent(press({ key: "r", ctrlKey: true })), null);
});

test("while armed: Enter/Space confirm, Esc cancels, r/w switch, movement disarms", () => {
  const armed = press({ key: "Enter", armed: true });
  assert.deepEqual(triageKeyIntent(armed), { kind: "confirm" });
  assert.deepEqual(triageKeyIntent(press({ key: " ", armed: true })), { kind: "confirm" });
  assert.deepEqual(triageKeyIntent(press({ key: "Escape", armed: true })), { kind: "cancel" });
  assert.deepEqual(triageKeyIntent(press({ key: "r", armed: true })), { kind: "armRight" });
  assert.deepEqual(triageKeyIntent(press({ key: "w", armed: true })), { kind: "armWrong" });
  assert.deepEqual(triageKeyIntent(press({ key: "j", armed: true })), { kind: "next" });
  assert.deepEqual(triageKeyIntent(press({ key: "k", armed: true })), { kind: "prev" });
  // d toggling is not part of the armed gesture set.
  assert.equal(triageKeyIntent(press({ key: "d", armed: true })), null);
});

test("triagePressFromEvent derives the press shape from an event and focus facts", () => {
  const p = triagePressFromEvent(
    { key: "j", ctrlKey: false, altKey: false, metaKey: false, repeat: false },
    { inText: false, modal: false },
    false,
  );
  assert.deepEqual(p, {
    key: "j",
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    repeat: false,
    isComposing: undefined,
    inText: false,
    modal: false,
    armed: false,
  });
});

test("reducer moves the roving index with clamping and clears the arm", () => {
  let state = initialTriageState;
  state = triageReducer(state, { type: "move", delta: 1, count: 3 });
  assert.equal(state.activeIndex, 1);
  state = triageReducer(state, { type: "move", delta: 1, count: 3 });
  assert.equal(state.activeIndex, 2);
  // At the last item, a forward move is a no-op reference.
  const atEnd = triageReducer(state, { type: "move", delta: 1, count: 3 });
  assert.equal(atEnd, state);
  // Backward clamps at 0.
  let atStart = triageReducer(initialTriageState, { type: "move", delta: -1, count: 3 });
  assert.equal(atStart.activeIndex, 0);
  assert.equal(triageReducer(atStart, { type: "move", delta: -1, count: 3 }), atStart);
  // Empty queue never moves.
  assert.equal(triageReducer(initialTriageState, { type: "move", delta: 1, count: 0 }), initialTriageState);

  // Movement drops a pending arm and the copied marker.
  const armed: TriageState = triageReducer(initialTriageState, {
    type: "arm",
    itemKey: "k0",
    verdict: "right",
  });
  assert.deepEqual(armed.armed, { itemKey: "k0", verdict: "right" });
  const moved = triageReducer(armed, { type: "move", delta: 1, count: 3 });
  assert.equal(moved.armed, null);
  assert.equal(moved.copiedKey, null);
  assert.equal(moved.activeIndex, 1);
});

test("reducer setActive clamps and clears the arm", () => {
  const state = triageReducer(initialTriageState, { type: "setActive", index: 5 });
  assert.equal(state.activeIndex, 5); // setActive is used with the real count via reconcile/move
  const clamped = triageReducer(state, { type: "reconcile", keys: ["a", "b"] });
  assert.equal(clamped.activeIndex, 1);
  const armed = triageReducer(initialTriageState, { type: "arm", itemKey: "a", verdict: "wrong" });
  const clicked = triageReducer(armed, { type: "setActive", index: 2 });
  assert.equal(clicked.armed, null);
  assert.equal(clicked.activeIndex, 2);
});

test("reducer toggles expansion per item and arms replace the verdict", () => {
  let state = triageReducer(initialTriageState, { type: "toggle", itemKey: "k0" });
  assert.equal(state.expanded.has("k0"), true);
  state = triageReducer(state, { type: "toggle", itemKey: "k1" });
  assert.equal(state.expanded.has("k0"), true);
  assert.equal(state.expanded.has("k1"), true);
  state = triageReducer(state, { type: "toggle", itemKey: "k0" });
  assert.equal(state.expanded.has("k0"), false);
  assert.equal(state.expanded.has("k1"), true);

  const right = triageReducer(initialTriageState, { type: "arm", itemKey: "k0", verdict: "right" });
  const wrong = triageReducer(right, { type: "arm", itemKey: "k0", verdict: "wrong" });
  assert.deepEqual(wrong.armed, { itemKey: "k0", verdict: "wrong" });
  const disarmed = triageReducer(wrong, { type: "disarm" });
  assert.equal(disarmed.armed, null);
  assert.equal(triageReducer(disarmed, { type: "disarm" }), disarmed);

  const copied = triageReducer(wrong, { type: "markCopied", itemKey: "k0" });
  assert.equal(copied.copiedKey, "k0");
});

test("reconcile drops state for items that left the queue and is referentially stable when unchanged", () => {
  const state: TriageState = {
    activeIndex: 2,
    expanded: new Set(["a", "b"]),
    armed: { itemKey: "a", verdict: "right" },
    copiedKey: "a",
  };
  const reconciled = triageReducer(state, { type: "reconcile", keys: ["b", "c"] });
  assert.equal(reconciled.activeIndex, 1); // clamp 2 -> last index of 2 keys
  assert.deepEqual([...reconciled.expanded], ["b"]);
  assert.equal(reconciled.armed, null); // armed key "a" gone
  assert.equal(reconciled.copiedKey, null);

  const stable = triageReducer(reconciled, { type: "reconcile", keys: ["b", "c"] });
  assert.equal(stable, reconciled);
});

test("triageIntentAction maps intents to reducer actions and guards confirm", () => {
  const state = initialTriageState;
  assert.deepEqual(triageIntentAction({ kind: "next" }, state, "k0", 3), {
    type: "move",
    delta: 1,
    count: 3,
  });
  assert.deepEqual(triageIntentAction({ kind: "togglePreview" }, state, "k0", 3), {
    type: "toggle",
    itemKey: "k0",
  });
  assert.equal(triageIntentAction({ kind: "togglePreview" }, state, null, 0), null);
  assert.deepEqual(triageIntentAction({ kind: "armWrong" }, state, "k0", 3), {
    type: "arm",
    itemKey: "k0",
    verdict: "wrong",
  });
  assert.deepEqual(triageIntentAction({ kind: "cancel" }, state, "k0", 3), { type: "disarm" });

  // Confirm without a matching arm is a no-op.
  assert.equal(triageIntentAction({ kind: "confirm" }, state, "k0", 3), null);
  const armed = triageReducer(state, { type: "arm", itemKey: "k0", verdict: "right" });
  assert.deepEqual(triageIntentAction({ kind: "confirm" }, armed, "k0", 3), {
    type: "markCopied",
    itemKey: "k0",
  });
  // The arm targets a different card than the active one (should not happen
  // via the UI, but the pure mapping must not confirm the wrong key).
  assert.equal(triageIntentAction({ kind: "confirm" }, armed, "k1", 3), null);
  assert.equal(triageIntentAction(null, state, "k0", 3), null);
});
