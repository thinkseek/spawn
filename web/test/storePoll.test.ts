// Wave 6 Slice 2 / issue #484 — behavior suite for the unified polling
// hook `web/src/storePoll.ts` and its projection over the page-wide
// `appStore` singleton.
//
// Two layers:
//   1. Pure decisions: `resolveSseIntervalMs` (the deleted ad-hoc hook's
//      4x live stretch with the `keepInterval` opt-out) and
//      `nextCheckedAt` (first answer / data change / 30 s throttle).
//   2. Real React 19 (`react-dom/client` createRoot) mounted through the
//      same hand-rolled MiniDom harness as frameworkW5Hardening.test.ts:
//      settled data/error folds, the `initial` paint thunk (first
//      registration only, wiped by resetData), referential stability of the
//      projected PollResult across a confirmed-unchanged (304-style)
//      revision with zero extra renders, the checkedAt throttle clock,
//      dynamic key switching with no stale flash and terminal release,
//      abort delivery on unmount, and the signed-out suspension ADT with
//      resume() re-read.
//
// The storePoll -> appStore -> api graph uses explicit `.ts` specifiers
// (homeApi.ts pins "./api.ts"), so this file needs no registerHooks
// resolve/load prelude. Production React is selected by setting
// NODE_ENV before the dynamic react/storePoll imports below.

import assert from "node:assert/strict";
import { test } from "node:test";

import type { PollResult, StorePollOptions } from "../src/storePoll.ts";

process.env.NODE_ENV = "production";

// ---------------------------------------------------------------------------
// MiniDom harness (copied from frameworkW5Hardening.test.ts: the small tree
// sufficient for react-dom's createRoot commit path).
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

  get dataset(): Record<string, string> {
    const data: Record<string, string> = {};
    for (const [name, value] of this.#attributes) {
      if (!name.startsWith("data-")) continue;
      data[name.slice(5).replace(/-([a-z])/g, (_, letter: string) => letter.toUpperCase())] = value;
    }
    return data;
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

function selectorMatcher(selector: string): (element: MiniElement) => boolean {
  const alternatives = selector.split(",").map((part) => {
    const shape = /^([a-z]+)((?:\[[a-z-]+(?:~?="[^"]*")?\])*)$/.exec(part.trim());
    if (!shape) throw new Error(`miniDom: unsupported selector ${selector}`);
    const tests = [...shape[2].matchAll(/\[([a-z-]+)(?:(~?=)"([^"]*)")?\]/g)].map(
      ([, name, operator, wanted]) =>
        (element: MiniElement) => {
          const value = element.getAttribute(name);
          if (value === null) return false;
          if (operator === undefined) return true;
          return operator === "=" ? value === wanted : value.split(/\s+/).includes(wanted);
        },
    );
    return (element: MiniElement) =>
      element.nodeName === shape[1].toUpperCase() && tests.every((test) => test(element));
  });
  return (element) => alternatives.some((matches) => matches(element));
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
    return descendantElements(this).filter(selectorMatcher(selector));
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
  location = { href: "http://w6s2.test/", search: "", hash: "" };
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
  return win;
}

/** Let React's scheduler and every queued microtask reach a standstill. */
async function miniSettle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
  await new Promise<void>((resolve) => setTimeout(resolve, 0));
}

// ---------------------------------------------------------------------------
// Dynamic module loading (after NODE_ENV=production and MiniDom install).
// ---------------------------------------------------------------------------

installMiniDom();
const React = await import("react");
const { createRoot } = await import("react-dom/client");
const storePoll = await import("../src/storePoll.ts");
const { appStore } = await import("../src/appStore.ts");
const {
  useStorePoll,
  nextCheckedAt,
  resolveSseIntervalMs,
  LIVE_STRETCH,
  LIVE_MIN_GAP_MS,
  CHECKED_AT_INTERVAL_MS,
} = storePoll;

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

let keyCounter = 0;
function uniqueKey(prefix: string): string {
  keyCounter += 1;
  return `w6s2-${prefix}-${keyCounter}`;
}

interface ScriptedCall<T> {
  signal: AbortSignal;
  resolve: (value: T) => void;
  reject: (reason: unknown) => void;
}

/** A loader whose reads stay pending until the test resolves/rejects them;
 * every delivered AbortSignal is recorded for abort assertions. */
function scriptedLoader<T>() {
  const calls: Array<{ signal: AbortSignal }> = [];
  const queue: Array<ScriptedCall<T>> = [];
  const load = (signal: AbortSignal): Promise<T> => {
    calls.push({ signal });
    return new Promise<T>((resolve, reject) => {
      queue.push({ signal, resolve, reject });
    });
  };
  return {
    load,
    calls,
    get pending(): number {
      return queue.length;
    },
    resolveNext(value: T): void {
      const next = queue.shift();
      if (!next) throw new Error("scriptedLoader: no pending read to resolve");
      next.resolve(value);
    },
    rejectNext(reason: unknown): void {
      const next = queue.shift();
      if (!next) throw new Error("scriptedLoader: no pending read to reject");
      next.reject(reason);
    },
  };
}

interface ProbeState<T> {
  renders: number;
  last: PollResult<T> | null;
}

interface ProbeConfig<T> {
  key: string;
  load: (signal: AbortSignal) => Promise<T>;
  intervalMs?: number;
  options?: StorePollOptions<T>;
}

/** A minimal consumer of the hook: one row per projected field so the
 * MiniDom tree exposes exactly what the hook returned. */
function createProbe<T>(config: ProbeConfig<T>, state: ProbeState<T>) {
  return function StorePollProbe() {
    const poll = useStorePoll<T>(
      config.key,
      config.load,
      config.intervalMs ?? 600_000,
      config.options ?? {},
    );
    state.renders += 1;
    state.last = poll;
    return React.createElement(
      "div",
      { "data-probe": "1" },
      React.createElement("span", { "data-role": "key" }, config.key),
      React.createElement(
        "span",
        { "data-role": "data" },
        poll.data === null || poll.data === undefined ? "none" : JSON.stringify(poll.data),
      ),
      React.createElement("span", { "data-role": "error" }, poll.error ?? ""),
      React.createElement(
        "span",
        { "data-role": "checked" },
        poll.checkedAt === null || poll.checkedAt === undefined ? "" : String(poll.checkedAt),
      ),
    );
  };
}

interface MountedProbe {
  root: ReturnType<typeof createRoot>;
  container: MiniElement;
}

async function mountProbe(Component: () => React.ReactElement): Promise<MountedProbe> {
  installMiniDom();
  const container = document.body.appendChild(document.createElement("div")) as unknown as MiniElement;
  const root = createRoot(container as unknown as Element);
  root.render(React.createElement(Component));
  await miniSettle();
  return { root, container };
}

async function unmountProbe(mounted: MountedProbe): Promise<void> {
  mounted.root.unmount();
  await miniSettle();
}

function roleText(container: MiniElement, role: string): string {
  const el = container.findAll((element) => element.getAttribute("data-role") === role)[0];
  return el ? el.textContent : "<missing>";
}

/** Deterministic Date.now clock for the checkedAt throttle tests. */
function stubClock(start: number) {
  const original = Date.now;
  const clock = {
    now: start,
    restore(): void {
      Date.now = original;
    },
    set(value: number): void {
      this.now = value;
    },
    advance(ms: number): void {
      this.now += ms;
    },
  };
  Date.now = (): number => clock.now;
  return clock;
}

const FLEET_TOPIC = ["fleet"] as const;

// ---------------------------------------------------------------------------
// Pure helper tests
// ---------------------------------------------------------------------------

test("resolveSseIntervalMs: the 4x live stretch and the keepInterval opt-out", () => {
  assert.equal(LIVE_STRETCH, 4);
  assert.equal(LIVE_MIN_GAP_MS, 750);
  assert.equal(CHECKED_AT_INTERVAL_MS, 30_000);
  assert.equal(resolveSseIntervalMs(2_000, false, false), 2_000);
  assert.equal(resolveSseIntervalMs(2_000, true, false), 8_000);
  assert.equal(resolveSseIntervalMs(2_000, true, true), 2_000);
  // Core Lines' own minute fold must not stretch to four minutes.
  assert.equal(resolveSseIntervalMs(60_000, true, true), 60_000);
  assert.equal(resolveSseIntervalMs(60_000, true, false), 240_000);
  // No live topics means no stretch even without keepInterval.
  assert.equal(resolveSseIntervalMs(15_000, false, false), 15_000);
  assert.equal(resolveSseIntervalMs(15_000, false, true), 15_000);
});

test("nextCheckedAt: unchecked stays null; checked emits on first/data-change/throttle", () => {
  const base = { checked: true, dataChanged: false, firstSettled: false, now: 1_000_000, lastEmittedAt: null };
  assert.equal(nextCheckedAt({ ...base, checked: false }), null, "unchecked polls never carry checkedAt");
  assert.equal(nextCheckedAt(base), 1_000_000, "first emission (no last timestamp) is now");
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 999_000, now: 1_000_000, firstSettled: true }),
    1_000_000,
    "first settled fold emits now even if a timestamp exists",
  );
  // Within the 30 s throttle with unchanged data: retain the previous timestamp
  // so the projected PollResult stays referentially stable.
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 1_000_000, now: 1_010_000 }),
    1_000_000,
    "10 s after emission: throttle retains the old checkedAt",
  );
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 1_000_000, now: 1_029_999 }),
    1_000_000,
    "29.999 s after emission: still throttled",
  );
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 1_000_000, now: 1_030_000 }),
    1_030_000,
    "exactly 30 s elapses: a new timestamp is emitted",
  );
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 1_000_000, now: 1_031_000 }),
    1_031_000,
    "31 s after emission: a new timestamp is emitted",
  );
  // A data change emits immediately regardless of the throttle window.
  assert.equal(
    nextCheckedAt({ ...base, lastEmittedAt: 1_000_000, now: 1_009_000, dataChanged: true }),
    1_009_000,
    "data change overrides the throttle",
  );
});

// ---------------------------------------------------------------------------
// React 19 + MiniDom integration tests over the shared appStore singleton.
// Every test uses a unique registry key and unmounts its root in finally so
// the retain effect's release cleanup aborts reads and clears poll timers.
// ---------------------------------------------------------------------------

test("useStorePoll renders the settled custom-loader data and delivers an AbortSignal", async () => {
  const key = uniqueKey("data");
  const loader = scriptedLoader<{ v: number }>();
  const state: ProbeState<{ v: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: number }> = { key, load: loader.load };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    assert.equal(loader.calls.length, 1, "retain kicks exactly one read on mount");
    assert.ok(loader.calls[0].signal instanceof AbortSignal, "the loader receives an AbortSignal");
    assert.equal(loader.calls[0].signal.aborted, false, "the mounted read's signal is live");
    assert.equal(roleText(mounted.container, "key"), key);
    assert.equal(roleText(mounted.container, "data"), "none", "pending read paints null data");
    assert.equal(state.last?.data, null);

    loader.resolveNext({ v: 42 });
    await miniSettle();

    assert.deepEqual(state.last?.data, { v: 42 });
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: 42 }));
    assert.equal(roleText(mounted.container, "error"), "");
    assert.equal(roleText(mounted.container, "checked"), "", "unchecked polls never show checkedAt");
  } finally {
    await unmountProbe(mounted);
  }
});

test("useStorePoll folds loader errors into error while retaining the last good data and recovers", async () => {
  const key = uniqueKey("error");
  const loader = scriptedLoader<{ v: number }>();
  const state: ProbeState<{ v: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: number }> = { key, load: loader.load, options: { live: FLEET_TOPIC } };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    loader.resolveNext({ v: 1 });
    await miniSettle();
    assert.deepEqual(state.last?.data, { v: 1 });

    // A live-topic invalidation drives a fresh read that fails.
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loader.calls.length, 2);
    loader.rejectNext(new Error("boom-42"));
    await miniSettle();

    assert.equal(state.last?.error, "boom-42", "the kernel folds the loader Error message");
    assert.deepEqual(state.last?.data, { v: 1 }, "the last good data stays painted on error");
    assert.equal(roleText(mounted.container, "error"), "boom-42");
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: 1 }));

    // A later successful read clears the error and advances the data.
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loader.calls.length, 3);
    loader.resolveNext({ v: 2 });
    await miniSettle();
    assert.equal(state.last?.error, null);
    assert.deepEqual(state.last?.data, { v: 2 });
    assert.equal(roleText(mounted.container, "error"), "");
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: 2 }));
  } finally {
    await unmountProbe(mounted);
  }
});

test("useStorePoll initial thunk paints the seed on first render, runs once, and is wiped by resetData", async () => {
  const key = uniqueKey("initial");
  const seed = { v: "seed" };
  const server = { v: "server" };
  const loader = scriptedLoader<{ v: string }>();
  let thunkCalls = 0;
  const state: ProbeState<{ v: string }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: string }> = {
    key,
    load: loader.load,
    options: { initial: () => {
      thunkCalls += 1;
      return seed;
    } },
  };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    // The thunk seed is painted by the render-phase registration itself,
    // before the scripted server read settles.
    assert.equal(thunkCalls, 1, "the initial thunk is evaluated at first registration only");
    assert.deepEqual(state.last?.data, seed);
    assert.equal(roleText(mounted.container, "data"), JSON.stringify(seed), "first paint shows the thunk seed");

    loader.resolveNext(server);
    await miniSettle();
    assert.deepEqual(state.last?.data, server, "the first server fold replaces the paint seed");
    assert.equal(thunkCalls, 1, "re-renders/re-registrations do not re-run the thunk");

    // A sign-out wipe clears the paint seed too; the existing entry is not
    // re-created, so the thunk must not repaint it.
    appStore.resetData({ revalidate: false });
    await miniSettle();
    assert.equal(state.last?.data, null);
    assert.equal(roleText(mounted.container, "data"), "none");
    assert.equal(thunkCalls, 1, "resetData wipes the seed without re-invoking the thunk");
  } finally {
    await unmountProbe(mounted);
    // Leave the singleton in the active ADT state for later tests.
    appStore.resume();
  }
});

test("useStorePoll unchecked projection stays referentially stable across a confirmed-unchanged revision", async () => {
  const key = uniqueKey("stable");
  const sameValue = { n: 1 };
  const changedValue = { n: 2 };
  const loader = scriptedLoader<{ n: number }>();
  const state: ProbeState<{ n: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ n: number }> = { key, load: loader.load, options: { live: FLEET_TOPIC } };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    loader.resolveNext(sameValue);
    await miniSettle();
    assert.equal(state.last?.data, sameValue);
    const firstResult = state.last;
    const rendersAfterFirst = state.renders;
    assert.ok(firstResult, "first settled PollResult exists");
    assert.equal(firstResult?.checkedAt, null);

    // A live-driven re-read returns the SAME object reference (the kernel's
    // 304/structural-sharing confirmation): the kernel still bumps revision
    // and advances updatedAt, but the projection memo must reuse the exact
    // PollResult and React must not re-render the probe.
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loader.calls.length, 2);
    loader.resolveNext(sameValue);
    await miniSettle();

    assert.equal(appStore.getSnapshot(key).revision, 3, "loading + first fold + confirmed-unchanged fold");
    assert.equal(state.last, firstResult, "the projected PollResult reference is reused");
    assert.equal(state.renders, rendersAfterFirst, "no extra React render for a 304-only confirmation");

    // A genuinely changed answer produces a new result and one render.
    appStore.invalidateTopics(FLEET_TOPIC);
    loader.resolveNext(changedValue);
    await miniSettle();
    assert.notEqual(state.last, firstResult);
    assert.deepEqual(state.last?.data, changedValue);
    assert.ok(state.renders > rendersAfterFirst, "a data change renders again");
  } finally {
    await unmountProbe(mounted);
  }
});

test("useStorePoll checked mode emits checkedAt on first answer, throttles 30 s, and overrides on data change", async () => {
  const key = uniqueKey("checked");
  const clock = stubClock(1_800_000_000_000);
  const sameValue = { n: 1 };
  const changedValue = { n: 2 };
  const loader = scriptedLoader<{ n: number }>();
  const state: ProbeState<{ n: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ n: number }> = {
    key,
    load: loader.load,
    options: { checked: true, live: FLEET_TOPIC },
  };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    loader.resolveNext(sameValue);
    await miniSettle();
    assert.equal(state.last?.checkedAt, 1_800_000_000_000, "first settled answer stamps the injected clock");
    assert.equal(roleText(mounted.container, "checked"), "1800000000000");
    const firstResult = state.last;

    // 10 s later an unchanged confirmation: throttle retains the timestamp
    // and the same PollResult object.
    clock.advance(10_000);
    appStore.invalidateTopics(FLEET_TOPIC);
    loader.resolveNext(sameValue);
    await miniSettle();
    assert.equal(state.last?.checkedAt, 1_800_000_000_000, "within 30 s the old checkedAt is retained");
    assert.equal(state.last, firstResult, "throttled confirmation reuses the PollResult");

    // At +31 s the throttle window elapses even with unchanged data.
    clock.set(1_800_000_031_000);
    appStore.invalidateTopics(FLEET_TOPIC);
    loader.resolveNext(sameValue);
    await miniSettle();
    assert.equal(state.last?.checkedAt, 1_800_000_031_000, "after 30 s a fresh checkedAt is emitted");
    assert.notEqual(state.last, firstResult);

    // A data change at +40 s emits immediately (only 9 s after the last).
    clock.set(1_800_000_040_000);
    appStore.invalidateTopics(FLEET_TOPIC);
    loader.resolveNext(changedValue);
    await miniSettle();
    assert.equal(state.last?.checkedAt, 1_800_000_040_000, "data change emits checkedAt immediately");
    assert.deepEqual(state.last?.data, changedValue);
  } finally {
    clock.restore();
    await unmountProbe(mounted);
  }
});

test("useStorePoll dynamic key switch paints the new key without a stale flash and terminates the old read", async () => {
  const keyA = uniqueKey("switch-a");
  const keyB = uniqueKey("switch-b");
  const loaderA = scriptedLoader<{ v: string }>();
  const loaderB = scriptedLoader<{ v: string }>();
  const state: ProbeState<{ v: string }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: string }> = {
    key: keyA,
    load: loaderA.load,
    options: { live: FLEET_TOPIC },
  };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    loaderA.resolveNext({ v: "A-1" });
    await miniSettle();
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: "A-1" }));

    // Arm a second A read that is still in flight when the key switches.
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loaderA.calls.length, 2);

    // Re-render the SAME probe component with a new key and a new loader.
    config.key = keyB;
    config.load = loaderB.load;
    mounted.root.render(React.createElement(Probe));
    await miniSettle();

    assert.equal(roleText(mounted.container, "key"), keyB, "the tree now names the new key");
    assert.equal(roleText(mounted.container, "data"), "none", "no stale A data flashes on the B paint");
    assert.equal(state.last?.data, null, "the projection switched to B's empty snapshot");
    assert.equal(loaderB.calls.length, 1, "the new key's retain kicked the new loader");
    assert.equal(loaderA.calls[1].signal.aborted, true, "release of key A aborts its in-flight read");

    // A's late settlement (the scripted loader ignores abort) must be
    // arbitrated as superseded by the refcount-0 terminal guard and must not
    // repopulate A or touch B.
    loaderA.resolveNext({ v: "A-late" });
    await miniSettle();
    assert.deepEqual(appStore.getSnapshot(keyA).data, { v: "A-1" }, "late A fold is rejected after release");
    assert.equal(roleText(mounted.container, "data"), "none", "B still pending after A's late answer");

    loaderB.resolveNext({ v: "B-ok" });
    await miniSettle();
    assert.deepEqual(state.last?.data, { v: "B-ok" });
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: "B-ok" }));
    assert.equal(loaderB.calls.length, 1, "the stable load delegate invoked the newest loader");
  } finally {
    await unmountProbe(mounted);
  }
});

test("useStorePoll unmount releases the key and aborts the pending read's signal", async () => {
  const key = uniqueKey("unmount");
  const loader = scriptedLoader<{ v: number }>();
  const state: ProbeState<{ v: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: number }> = { key, load: loader.load };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  assert.equal(loader.calls.length, 1);
  assert.equal(loader.calls[0].signal.aborted, false);

  await unmountProbe(mounted);

  assert.equal(loader.calls[0].signal.aborted, true, "the retain cleanup release aborts the read");
});

test("useStorePoll honors the signed-out suspension ADT and resume() re-reads retained keys", async () => {
  const key = uniqueKey("suspend");
  const loader = scriptedLoader<{ v: number }>();
  const state: ProbeState<{ v: number }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: number }> = { key, load: loader.load, options: { live: FLEET_TOPIC } };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    loader.resolveNext({ v: 1 });
    await miniSettle();
    assert.deepEqual(state.last?.data, { v: 1 });
    assert.equal(loader.calls.length, 1);

    // Real sign-out wipe: revalidate:false enters suspension and clears the
    // snapshot; the mounted hook paints null.
    appStore.resetData({ revalidate: false });
    await miniSettle();
    assert.equal(state.last?.data, null);
    assert.equal(roleText(mounted.container, "data"), "none");

    // Every kick entry point is gated while suspended: a live invalidation
    // must not start a second read.
    appStore.invalidateTopics(FLEET_TOPIC);
    await miniSettle();
    assert.equal(loader.calls.length, 1, "suspended store starts no read on invalidation");

    // Explicit recovery leaves suspension and immediately revalidates the
    // still-retained entry.
    appStore.resume();
    await miniSettle();
    assert.equal(loader.calls.length, 2, "resume() kicks the retained key");
    loader.resolveNext({ v: 2 });
    await miniSettle();
    assert.deepEqual(state.last?.data, { v: 2 });
    assert.equal(roleText(mounted.container, "data"), JSON.stringify({ v: 2 }));
  } finally {
    await unmountProbe(mounted);
    appStore.resume();
  }
});
