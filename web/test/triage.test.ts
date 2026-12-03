import { test } from "node:test";
import assert from "node:assert/strict";

import { triageKeyIntent } from "../src/keys.ts";
import type { TriagePress } from "../src/keys.ts";
import {
  ALERT_JUDGE_VERDICTS,
  createTriageKeyDownHandler,
  initialTriageState,
  isTriageJudgeable,
  judgeCommand,
  shellQuoteArg,
  triageIntentAction,
  triagePressFromEvent,
  triageReducer,
  type TriageAction,
  type TriageState,
} from "../src/triage.ts";
import type { HomeActionItem } from "../src/homeModel.ts";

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

// ---- R2 P1-3: the real guard-ordered keydown factory ----------------------

interface FakeKeyEvent {
  key: string;
  ctrlKey: boolean;
  altKey: boolean;
  metaKey: boolean;
  repeat: boolean;
  isComposing?: boolean;
  target: unknown;
  defaultPrevented: boolean;
  preventDefault(): void;
}

/** A keydown-shaped event whose `preventDefault` flips a tracked flag (the
 * browser sets `defaultPrevented`; the fake mirrors that). */
function keyEvent(key: string, init: Partial<FakeKeyEvent> = {}): FakeKeyEvent {
  const event: FakeKeyEvent = {
    key,
    ctrlKey: false,
    altKey: false,
    metaKey: false,
    repeat: false,
    isComposing: false,
    target: null,
    defaultPrevented: false,
    preventDefault() {
      event.defaultPrevented = true;
    },
    ...init,
  };
  return event;
}

function alertQueueItem(key: string, verdict?: string | null): HomeActionItem {
  return {
    key,
    tone: "act",
    since_ms: 1_700_000_000_000,
    session_id: "session_t",
    agent_id: "agent_t",
    subject: {
      kind: "alert",
      alert_key: key.replace(/^alert:/, ""),
      alert_kind: "command_failed",
      subject: "worker",
      text: "command `cargo test` exited 1",
      ...(verdict === undefined ? {} : { verdict }),
    },
    capability: { kind: "info_only" },
  } as unknown as HomeActionItem;
}

function questionQueueItem(key: string): HomeActionItem {
  return {
    key,
    tone: "act",
    since_ms: 1_700_000_000_000,
    session_id: "session_t",
    agent_id: "agent_t",
    subject: { kind: "supervisor_question", text: "need an owner decision?" },
    capability: { kind: "info_only" },
  } as unknown as HomeActionItem;
}

interface HandlerHarness {
  handler: ReturnType<typeof createTriageKeyDownHandler>;
  actions: TriageAction[];
  confirms: Array<{ key: string; verdict: "right" | "wrong" }>;
  navigations: number[];
}

function handlerHarness(
  items: readonly HomeActionItem[],
  state: TriageState = initialTriageState,
): HandlerHarness {
  const actions: TriageAction[] = [];
  const confirms: HandlerHarness["confirms"] = [];
  const navigations: number[] = [];
  const handler = createTriageKeyDownHandler({
    state: () => state,
    queue: () => items,
    isJudgeable: isTriageJudgeable,
    focus: () => ({ inText: false, modal: false }),
    dispatch: (action) => actions.push(action),
    onNavigate: (delta) => navigations.push(delta),
    onConfirm: (item, verdict) => confirms.push({ key: item.key, verdict }),
  });
  return { handler, actions, confirms, navigations };
}

test("P1-3 empty queue with no arm: every triage key passes through without preventDefault or dispatch", () => {
  const h = handlerHarness([]);
  for (const key of ["ArrowDown", "ArrowUp", " ", "j", "k", "r", "w"]) {
    const event = keyEvent(key);
    h.handler(event);
    assert.equal(
      event.defaultPrevented,
      false,
      `key ${JSON.stringify(key)} on an empty queue must not preventDefault`,
    );
  }
  assert.deepEqual(h.actions, []);
  assert.deepEqual(h.confirms, []);
  assert.deepEqual(h.navigations, []);
});

test("P1-3 r/w are inert on non-alert and on judged alerts", () => {
  const question = questionQueueItem("q:1");
  const judged = alertQueueItem("alert:command_failed:1", "right");
  // A whitespace-only verdict is not an effective judgment (the Rust DTO
  // filters blank verdicts to None); the trim predicate treats it as unjudged.
  const blankVerdict = alertQueueItem("alert:command_failed:2", "   ");
  assert.equal(isTriageJudgeable(question), false);
  assert.equal(isTriageJudgeable(judged), false);
  assert.equal(isTriageJudgeable(blankVerdict), true);
  assert.equal(isTriageJudgeable(alertQueueItem("alert:command_failed:3", null)), true);
  assert.equal(isTriageJudgeable(alertQueueItem("alert:command_failed:4")), true);

  for (const items of [[question], [judged]]) {
    for (const key of ["r", "w"]) {
      const h = handlerHarness(items);
      const event = keyEvent(key);
      h.handler(event);
      assert.equal(event.defaultPrevented, false, `${key} on a non-judgeable card`);
      assert.deepEqual(h.actions, [], `${key} must not dispatch an arm`);
    }
  }

  // A blank/whitespace verdict still arms (defensive trim semantics).
  const blankH = handlerHarness([blankVerdict]);
  const blankKey = keyEvent("r");
  blankH.handler(blankKey);
  assert.equal(blankKey.defaultPrevented, true);
  assert.deepEqual(blankH.actions, [
    { type: "arm", itemKey: "alert:command_failed:2", verdict: "right" },
  ]);
});

test("P1-3 r/w on an unjudged alert preventDefault and dispatch the matching arm", () => {
  const alert = alertQueueItem("alert:command_failed:9");

  const hr = handlerHarness([alert]);
  const right = keyEvent("r");
  hr.handler(right);
  assert.equal(right.defaultPrevented, true);
  assert.deepEqual(hr.actions, [
    { type: "arm", itemKey: "alert:command_failed:9", verdict: "right" },
  ]);

  const hw = handlerHarness([alert]);
  const wrong = keyEvent("w");
  hw.handler(wrong);
  assert.equal(wrong.defaultPrevented, true);
  assert.deepEqual(hw.actions, [
    { type: "arm", itemKey: "alert:command_failed:9", verdict: "wrong" },
  ]);
});

test("P1-3 navigation dispatches move + onNavigate; the interactive-activate guard owns Enter/Space on controls", () => {
  const a = alertQueueItem("alert:a:1");
  const b = alertQueueItem("alert:b:2");

  const nav = handlerHarness([a, b]);
  const down = keyEvent("ArrowDown");
  nav.handler(down);
  assert.equal(down.defaultPrevented, true);
  assert.deepEqual(nav.actions, [{ type: "move", delta: 1, count: 2 }]);
  assert.deepEqual(nav.navigations, [1]);

  // Enter focused on a real button inside the card: native activation wins.
  const onButton = keyEvent("Enter", {
    target: {
      closest: (selector: string) => (selector.includes("button") ? {} : null),
    },
  });
  const guarded = handlerHarness([a, b]);
  guarded.handler(onButton);
  assert.equal(onButton.defaultPrevented, false);
  assert.deepEqual(guarded.actions, []);

  // Space on a non-interactive target toggles the active card.
  const toggle = handlerHarness([a, b]);
  const space = keyEvent(" ");
  toggle.handler(space);
  assert.equal(space.defaultPrevented, true);
  assert.deepEqual(toggle.actions, [{ type: "toggle", itemKey: a.key }]);
});

test("P1-3 confirm invokes the host callback only for a matching judgeable arm; cancel disarms", () => {
  const alert = alertQueueItem("alert:confirm:1");
  const armed = triageReducer(initialTriageState, {
    type: "arm",
    itemKey: alert.key,
    verdict: "right",
  });

  const confirmH = handlerHarness([alert], armed);
  const enter = keyEvent("Enter");
  confirmH.handler(enter);
  assert.equal(enter.defaultPrevented, true);
  assert.deepEqual(confirmH.confirms, [{ key: alert.key, verdict: "right" }]);
  // The factory owns the gesture guard; the adapter owns copy + markCopied.
  assert.deepEqual(confirmH.actions, []);

  const cancelH = handlerHarness([alert], armed);
  const escape = keyEvent("Escape");
  cancelH.handler(escape);
  assert.equal(escape.defaultPrevented, true);
  assert.deepEqual(cancelH.actions, [{ type: "disarm" }]);

  // A stale arm on a card that gained a verdict is blocked at confirm.
  const judged = alertQueueItem("alert:confirm:2", "right");
  const staleArmed: TriageState = {
    ...initialTriageState,
    armed: { itemKey: judged.key, verdict: "right" },
  };
  const judgedH = handlerHarness([judged], staleArmed);
  const enterJudged = keyEvent("Enter");
  judgedH.handler(enterJudged);
  assert.equal(enterJudged.defaultPrevented, false);
  assert.deepEqual(judgedH.confirms, []);
  assert.deepEqual(judgedH.actions, []);

  // An arm naming a different card than the active one never confirms.
  const other = alertQueueItem("alert:other:3");
  const mismatchH = handlerHarness([other], armed);
  const enterMismatch = keyEvent("Enter");
  mismatchH.handler(enterMismatch);
  assert.equal(enterMismatch.defaultPrevented, false);
  assert.deepEqual(mismatchH.confirms, []);
});

test("P1-3 reconcile judgeableKeys disarms verdict-locked arms and keeps/stabilizes judgeable ones", () => {
  const armed = triageReducer(initialTriageState, {
    type: "arm",
    itemKey: "alert:a:1",
    verdict: "right",
  });

  const disarmed = triageReducer(armed, {
    type: "reconcile",
    keys: ["alert:a:1"],
    judgeableKeys: [],
  });
  assert.equal(disarmed.armed, null);

  const kept = triageReducer(armed, {
    type: "reconcile",
    keys: ["alert:a:1"],
    judgeableKeys: ["alert:a:1"],
  });
  assert.equal(kept, armed, "a still-judgeable arm preserves the exact state reference");
  assert.equal(kept.armed, armed.armed);

  const stableAgain = triageReducer(kept, {
    type: "reconcile",
    keys: ["alert:a:1"],
    judgeableKeys: ["alert:a:1"],
  });
  assert.equal(stableAgain, kept);

  // Omitting judgeableKeys keeps the legacy key-presence-only behavior.
  const legacy = triageReducer(armed, { type: "reconcile", keys: ["alert:a:1"] });
  assert.equal(legacy.armed?.itemKey, "alert:a:1");

  // A key that left the queue is dropped even if it is still judgeable.
  const gone = triageReducer(armed, {
    type: "reconcile",
    keys: ["alert:b:2"],
    judgeableKeys: ["alert:a:1"],
  });
  assert.equal(gone.armed, null);
});
