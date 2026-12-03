import { test } from "node:test";
import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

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

// Production React build before any React import: the DOM-behavior tests at
// the end mount the real `useTriage` hook from TriagePanel.tsx. The static
// imports above are pure .ts modules (no React), so React first evaluates
// inside the dynamic imports in those tests, after this assignment.
process.env.NODE_ENV = "production";

const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

// Same combined loader prelude as frameworkW5Hardening/agentsConsoleRendered:
// bundler-style extensionless relative specs under src resolve to .ts/.tsx,
// and src .tsx is transpiled with the classic React JSX runtime.
registerHooks({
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
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.split("?")[0].endsWith(".tsx")) {
      return nextLoad(url, context);
    }
    const { outputText } = ts.transpileModule(readFileSync(new URL(url.split("?")[0]), "utf8"), {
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

// ---------------------------------------------------------------------------
// Issue #484 item 7 — real React mount of the `useTriage` window-keyboard
// layer. The MiniDom tree harness is the same shape as
// frameworkW5Hardening/agentsConsoleRendered (capture-then-bubble events),
// with Element.closest() and a selector matcher that handles the bare
// attribute selectors `focusOf` queries (`[aria-modal="true"]`) and the
// triage interactive-activation comma list (including single-quoted
// `[role='button']`).
// ---------------------------------------------------------------------------

type MiniListener = (event: MiniEvent) => void;

interface MiniEvent {
  type: string;
  target: MiniElement;
  bubbles: boolean;
  cancelable: boolean;
  defaultPrevented: boolean;
  timeStamp: number;
  preventDefault(): void;
  stopPropagation(): void;
  [field: string]: unknown;
}

class MiniEventTarget {
  #listeners = new Map<string, Set<MiniListener>>();

  addEventListener(type: string, listener: MiniListener, options?: boolean | { capture?: boolean }): void {
    const key = `${type}:${typeof options === "boolean" ? options : Boolean(options?.capture)}`;
    const set = this.#listeners.get(key) ?? new Set<MiniListener>();
    set.add(listener);
    this.#listeners.set(key, set);
  }

  removeEventListener(type: string, listener: MiniListener, options?: boolean | { capture?: boolean }): void {
    const key = `${type}:${typeof options === "boolean" ? options : Boolean(options?.capture)}`;
    this.#listeners.get(key)?.delete(listener);
  }

  deliver(event: MiniEvent, capture: boolean): void {
    for (const listener of [...(this.#listeners.get(`${event.type}:${capture}`) ?? [])]) {
      listener(event);
    }
  }
}

class MiniNode extends MiniEventTarget {
  nodeType: number;
  nodeName: string;
  ownerDocument: MiniDocument | null;
  parentNode: MiniNode | null = null;
  childNodes: MiniNode[] = [];

  constructor(nodeType: number, nodeName: string, ownerDocument: MiniDocument | null) {
    super();
    this.nodeType = nodeType;
    this.nodeName = nodeName;
    this.ownerDocument = ownerDocument;
  }

  get isConnected(): boolean {
    let node: MiniNode = this;
    while (node.parentNode) node = node.parentNode;
    return node.nodeType === 9;
  }

  appendChild<T extends MiniNode>(child: T): T {
    return this.insertBefore(child, null);
  }

  insertBefore<T extends MiniNode>(child: T, before: MiniNode | null): T {
    child.parentNode?.removeChild(child);
    const at = before === null ? this.childNodes.length : this.childNodes.indexOf(before);
    if (at < 0) throw new Error("insertBefore: the reference node is not a child");
    this.childNodes.splice(at, 0, child);
    child.parentNode = this;
    return child;
  }

  removeChild<T extends MiniNode>(child: T): T {
    const at = this.childNodes.indexOf(child);
    if (at < 0) throw new Error("removeChild: not a child");
    this.childNodes.splice(at, 1);
    child.parentNode = null;
    return child;
  }

  get textContent(): string {
    return this.childNodes.map((child) => child.textContent).join("");
  }

  set textContent(text: string) {
    for (const child of [...this.childNodes]) this.removeChild(child);
    if (text && this.ownerDocument) this.appendChild(this.ownerDocument.createTextNode(text));
  }
}

class MiniText extends MiniNode {
  nodeValue: string;

  constructor(text: string, ownerDocument: MiniDocument) {
    super(3, "#text", ownerDocument);
    this.nodeValue = text;
  }

  override get textContent(): string {
    return this.nodeValue;
  }

  override set textContent(text: string) {
    this.nodeValue = text;
  }
}

const MINI_HTML_NAMESPACE = "http://www.w3.org/1999/xhtml";

function miniMatchesSelector(element: MiniElement, selector: string): boolean {
  return selector.split(",").some((rawAlternative) => {
    const alternative = rawAlternative.trim();
    const shape = /^([a-zA-Z0-9-]+)?((?:\[[^\]]+\])*)$/.exec(alternative);
    if (!shape) throw new Error(`miniDom: unsupported selector ${selector}`);
    const tag = shape[1];
    if (tag && element.nodeName !== tag.toUpperCase()) return false;
    const predicates = [...shape[2].matchAll(
      /\[([a-zA-Z-]+)(?:([~^$*|]?=)(?:"([^"]*)"|'([^']*)'|([^\]'"]+)))?\]/g,
    )];
    for (const predicate of predicates) {
      const name = predicate[1];
      const operator = predicate[2] ?? "";
      const wanted = predicate[3] ?? predicate[4] ?? predicate[5] ?? "";
      const value = element.getAttribute(name);
      if (value === null) return false;
      if (operator === "") continue;
      if (operator === "=") {
        if (value !== wanted) return false;
      } else if (operator === "~=") {
        if (!value.split(/\s+/).includes(wanted)) return false;
      } else {
        throw new Error(`miniDom: unsupported selector operator ${operator} in ${selector}`);
      }
    }
    return true;
  });
}

class MiniElement extends MiniNode {
  tagName: string;
  namespaceURI: string;
  style: Record<string, unknown> = {};
  #attributes = new Map<string, string>();
  onclick: unknown = null;
  value?: string;
  isContentEditable = false;

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === MINI_HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
  }

  setAttribute(name: string, value: unknown): void {
    this.#attributes.set(name, String(value));
  }

  setAttributeNS(_namespace: string | null, name: string, value: unknown): void {
    this.setAttribute(name, value);
  }

  getAttribute(name: string): string | null {
    return this.#attributes.get(name) ?? null;
  }

  hasAttribute(name: string): boolean {
    return this.#attributes.has(name);
  }

  removeAttribute(name: string): void {
    this.#attributes.delete(name);
  }

  focus(): void {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }

  blur(): void {
    if (this.ownerDocument?.activeElement === this) {
      this.ownerDocument.activeElement = this.ownerDocument.body;
    }
  }

  closest(selector: string): MiniElement | null {
    for (let node: MiniNode | null = this; node instanceof MiniElement; node = node.parentNode) {
      if (miniMatchesSelector(node, selector)) return node;
    }
    return null;
  }

  findAll(accept: (element: MiniElement) => boolean): MiniElement[] {
    const found: MiniElement[] = [];
    const walk = (node: MiniNode) => {
      for (const child of node.childNodes) {
        if (child instanceof MiniElement) {
          if (accept(child)) found.push(child);
          walk(child);
        }
      }
    };
    walk(this);
    return found;
  }
}

function descendantElements(root: MiniNode): MiniElement[] {
  const found: MiniElement[] = [];
  const walk = (node: MiniNode) => {
    for (const child of node.childNodes) {
      if (child instanceof MiniElement) {
        found.push(child);
        walk(child);
      }
    }
  };
  walk(root);
  return found;
}

class MiniDocument extends MiniNode {
  documentElement: MiniElement;
  head: MiniElement;
  body: MiniElement;
  activeElement: MiniElement;
  defaultView: MiniWindow | null = null;
  visibilityState = "visible";
  hidden = false;
  oninput: unknown = null;

  constructor() {
    super(9, "#document", null);
    this.documentElement = this.appendChild(this.createElement("html"));
    this.head = this.documentElement.appendChild(this.createElement("head"));
    this.body = this.documentElement.appendChild(this.createElement("body"));
    this.activeElement = this.body;
  }

  createElement(tag: string): MiniElement {
    return new MiniElement(tag, MINI_HTML_NAMESPACE, this);
  }

  createElementNS(namespaceURI: string, tag: string): MiniElement {
    return new MiniElement(tag, namespaceURI, this);
  }

  createTextNode(text: string): MiniText {
    return new MiniText(text, this);
  }

  querySelectorAll(selector: string): MiniElement[] {
    return descendantElements(this).filter((element) => miniMatchesSelector(element, selector));
  }

  querySelector(selector: string): MiniElement | null {
    return this.querySelectorAll(selector)[0] ?? null;
  }
}

class MiniStorage {
  #items = new Map<string, string>();
  getItem(key: string): string | null {
    return this.#items.get(key) ?? null;
  }
  setItem(key: string, value: string): void {
    this.#items.set(key, String(value));
  }
  removeItem(key: string): void {
    this.#items.delete(key);
  }
}

class MiniWindow extends MiniEventTarget {
  document: MiniDocument;
  event: MiniEvent | undefined = undefined;
  HTMLIFrameElement = class HTMLIFrameElement {};
  CompositionEvent = class CompositionEvent {};
  location = { href: "http://triage.test/", search: "", hash: "" };
  history = { replaceState() {} };
  localStorage = new MiniStorage();
  sessionStorage = new MiniStorage();
  setTimeout = (handler: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) =>
    setTimeout(handler, ms, ...args).unref();
  setInterval = (handler: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) =>
    setInterval(handler, ms, ...args).unref();
  clearTimeout = clearTimeout;
  clearInterval = clearInterval;

  constructor(document: MiniDocument) {
    super();
    this.document = document;
    document.defaultView = this;
  }
}

function installMiniDom(): MiniWindow {
  const win = new MiniWindow(new MiniDocument());
  for (const [name, value] of Object.entries({
    window: win,
    document: win.document,
    localStorage: win.localStorage,
    sessionStorage: win.sessionStorage,
  })) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  // The hook's onNavigate path and React's scheduler may look these up.
  Object.defineProperty(globalThis, "requestAnimationFrame", {
    value: (callback: (time: number) => void) => setTimeout(() => callback(performance.now()), 0),
    configurable: true,
    writable: true,
  });
  Object.defineProperty(globalThis, "cancelAnimationFrame", {
    value: (id: unknown) => clearTimeout(id as NodeJS.Timeout),
    configurable: true,
    writable: true,
  });
  return win;
}

/** Install a recording `navigator.clipboard` (Node ships no clipboard). */
function installClipboard(): string[] {
  const copied: string[] = [];
  Object.defineProperty(globalThis.navigator, "clipboard", {
    value: {
      writeText: async (command: string) => {
        copied.push(command);
      },
    },
    configurable: true,
  });
  return copied;
}

function miniFire(target: MiniElement, type: string, init: Record<string, unknown> = {}): MiniEvent {
  const win = target.ownerDocument?.defaultView;
  if (!win) throw new Error("miniFire: the target has no window");
  if (!target.isConnected) throw new Error(`miniFire: the ${type} target is not in the document`);
  let stopped = false;
  const event: MiniEvent = {
    type,
    target,
    bubbles: true,
    cancelable: true,
    defaultPrevented: false,
    timeStamp: performance.now(),
    preventDefault() {
      event.defaultPrevented = true;
    },
    stopPropagation() {
      stopped = true;
    },
    ...init,
  };
  const path: MiniEventTarget[] = [];
  for (let node: MiniNode | null = target; node; node = node.parentNode) path.push(node);
  path.push(win);
  win.event = event;
  try {
    for (const node of [...path].reverse()) {
      if (!stopped) node.deliver(event, true);
    }
    for (const node of path) {
      if (!stopped) node.deliver(event, false);
    }
  } finally {
    win.event = undefined;
  }
  return event;
}

async function miniSettle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}

const KEYDOWN_INIT = {
  ctrlKey: false,
  altKey: false,
  metaKey: false,
  repeat: false,
} as const;

test("#484 item 3/7 useTriage attaches keydown only while enabled and detaches when the queue empties", async () => {
  const win = installMiniDom();
  const adds: string[] = [];
  const removes: string[] = [];
  const rawAdd = win.addEventListener.bind(win);
  const rawRemove = win.removeEventListener.bind(win);
  win.addEventListener = ((type: string, listener: MiniListener, options?: unknown) => {
    if (type === "keydown") adds.push(type);
    return rawAdd(type, listener, options as boolean | { capture?: boolean } | undefined);
  }) as typeof win.addEventListener;
  win.removeEventListener = ((type: string, listener: MiniListener, options?: unknown) => {
    if (type === "keydown") removes.push(type);
    return rawRemove(type, listener, options as boolean | { capture?: boolean } | undefined);
  }) as typeof win.removeEventListener;

  const React = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { useTriage } = await import("../src/components/home/TriagePanel.tsx");

  let api: { state: TriageState } | null = null;
  function Probe({ acts }: { acts: readonly HomeActionItem[] }) {
    api = useTriage(acts);
    return React.createElement("ul", { ref: (api as unknown as { listRef: unknown }).listRef });
  }

  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);
  const empty: readonly HomeActionItem[] = [];
  const alert = alertQueueItem("alert:command_failed:123");

  root.render(React.createElement(Probe, { acts: empty }));
  await miniSettle();
  assert.deepEqual(adds, [], "empty queue with no pending arm installs NO window keydown layer (item 3)");

  root.render(React.createElement(Probe, { acts: [alert] }));
  await miniSettle();
  assert.deepEqual(adds, ["keydown"], "the non-empty queue attaches exactly one keydown listener");
  assert.deepEqual(removes, [], "the disabled effect left no listener to remove");

  const rEvent = miniFire(document.body, "keydown", { key: "r", ...KEYDOWN_INIT });
  await miniSettle();
  assert.equal(rEvent.defaultPrevented, true, "r on the judgeable alert prevents the default key behavior");
  assert.ok(api?.state.armed, "the r gesture arms the active alert");
  assert.equal(api?.state.armed?.itemKey, "alert:command_failed:123");
  assert.equal(api?.state.armed?.verdict, "right");

  const escapeEvent = miniFire(document.body, "keydown", { key: "Escape", ...KEYDOWN_INIT });
  await miniSettle();
  assert.equal(escapeEvent.defaultPrevented, true, "Escape while armed is handled");
  assert.equal(api?.state.armed, null, "Escape disarms the pending judgment");

  root.render(React.createElement(Probe, { acts: empty }));
  await miniSettle();
  assert.deepEqual(removes, ["keydown"], "emptying the queue with no arm runs the cleanup and removes the listener");

  const afterDetach = miniFire(document.body, "keydown", { key: "r", ...KEYDOWN_INIT });
  assert.equal(
    afterDetach.defaultPrevented,
    false,
    "after detach the global layer is gone and r keeps native behavior",
  );

  root.unmount();
  await miniSettle();
});

test("#484 item 7 useTriage Enter confirm copies the exact judge command and records copiedKey", async () => {
  installMiniDom();
  const copied = installClipboard();

  const React = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { useTriage } = await import("../src/components/home/TriagePanel.tsx");

  let api: { state: TriageState } | null = null;
  function Probe({ acts }: { acts: readonly HomeActionItem[] }) {
    api = useTriage(acts);
    return React.createElement("ul", { ref: (api as unknown as { listRef: unknown }).listRef });
  }

  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);
  const alert = alertQueueItem("alert:command_failed:123");

  root.render(React.createElement(Probe, { acts: [alert] }));
  await miniSettle();

  const rEvent = miniFire(document.body, "keydown", { key: "r", ...KEYDOWN_INIT });
  await miniSettle();
  assert.equal(rEvent.defaultPrevented, true);
  assert.equal(api?.state.armed?.verdict, "right", "r arms the right verdict");

  const enterEvent = miniFire(document.body, "keydown", { key: "Enter", ...KEYDOWN_INIT });
  await miniSettle();
  assert.equal(
    enterEvent.defaultPrevented,
    true,
    "Enter on the armed alert (focus on body, no interactive ancestor) confirms and prevents default",
  );
  assert.deepEqual(
    copied,
    ["spawn alert judge command_failed:123 right"],
    "the clipboard receives the exact unquoted CLI command",
  );
  assert.equal(
    api?.state.copiedKey,
    "alert:command_failed:123",
    "the confirm dispatches markCopied for the active alert key",
  );

  root.unmount();
  await miniSettle();
});
