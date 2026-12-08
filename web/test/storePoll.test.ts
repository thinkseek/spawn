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
// (homeApi.ts pins "./api.ts"), so the hook-layer tests need no
// registerHooks prelude. The R3 R2-5 regression additionally mounts the
// REAL TSX ScorecardView (and its .tsx dependency graph), so a
// registerHooks resolve/load prelude (same proven shape as
// agentsConsoleRendered.test.ts) is installed below before that import.
// Production React is selected by setting NODE_ENV before the dynamic
// react/storePoll imports below.

import { registerHooks } from "node:module";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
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

class MiniComment extends MiniNode {
  nodeValue: string;

  constructor(text: string, ownerDocument: MiniDocument) {
    super(8, "#comment", ownerDocument);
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

  // MiniDom has no native <option> selectedness / single-select deselection.
  // react-dom's select commit (`updateOptions`) only marks the matching
  // <option> `selected = true` and relies on the browser to clear its
  // siblings; emulate that invariant here so a select's effective value
  // (resolved from the selected option by `miniSelectValue`) matches a real
  // browser across controlled value changes and option removal.
  #selected = false;
  get selected(): boolean {
    return this.#selected;
  }
  set selected(next: boolean) {
    this.#selected = Boolean(next);
    if (next && this.nodeName === "OPTION") {
      const parent = this.parentNode;
      if (
        parent instanceof MiniElement &&
        parent.nodeName === "SELECT" &&
        !(parent as unknown as { multiple?: boolean }).multiple
      ) {
        for (const sibling of parent.findAll((element) => element.nodeName === "OPTION")) {
          if (sibling !== this) sibling.selected = false;
        }
      }
    }
  }

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === MINI_HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
    if (tag === "OPTION" || tag === "SELECT" || tag === "INPUT" || tag === "TEXTAREA") {
      this.value = "";
    }
  }

  setAttribute(name: string, value: unknown): void {
    this.#attributes.set(name, String(value));
    // An <option>'s value is its attribute; react-dom's select updateOptions
    // reads the `value` property of each option.
    if (name === "value" && this.nodeName === "OPTION") this.value = String(value);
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

  /** What a <select> offers react-dom's updateOptions: its <option>
   *  descendants in document order. */
  get options(): MiniElement[] {
    return this.findAll((element) => element.nodeName === "OPTION");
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

  createComment(text: string): MiniComment {
    return new MiniComment(text, this);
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
const { appStore, APP_STORE_MAX_ENTRIES } = await import("../src/appStore.ts");
const {
  useStorePoll,
  useStoreResetCount,
  nextCheckedAt,
  nextFreshness,
  resolveSseIntervalMs,
  pollStoreKey,
  LIVE_STRETCH,
  LIVE_MIN_GAP_MS,
  CHECKED_AT_INTERVAL_MS,
} = storePoll;

// ---------------------------------------------------------------------------
// TSX loading prelude for the real ScorecardView mount (R3 R2-5). Node strips
// types from `.ts` itself but knows no JSX; extensionless relative specifiers
// resolve the way the bundler does (`.ts` then `.tsx`). The transpile emits
// the automatic jsx-runtime, so no global React is required by TSX modules.
// ---------------------------------------------------------------------------

const tsModule = (await import("typescript")).default;
const SRC_URL = new URL("../src/", import.meta.url).href;

registerHooks({
  resolve(specifier, context, nextResolve) {
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(SRC_URL) &&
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
    if (!url.startsWith(SRC_URL) || !url.endsWith(".tsx")) return nextLoad(url, context);
    const { outputText } = tsModule.transpileModule(readFileSync(new URL(url), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: {
        jsx: tsModule.JsxEmit.ReactJSX,
        module: tsModule.ModuleKind.ESNext,
        target: tsModule.ScriptTarget.ES2022,
      },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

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

test("nextCheckedAt: checkedAt advances only on NEW non-null server confirmations", () => {
  // Base decision: a checked poll whose first real confirmation carries
  // updatedAt T=1_000_000; the projection has not observed any timestamp yet.
  const base = {
    checked: true,
    updatedAt: 1_000_000,
    lastUpdatedAt: null,
    dataChanged: false,
    lastCheckedAt: null,
  };
  assert.equal(nextCheckedAt({ ...base, checked: false }), null, "unchecked polls never carry checkedAt");
  assert.equal(nextCheckedAt(base), 1_000_000, "first NEW confirmation stamps its server updatedAt");

  // A loading/paint revision carries updatedAt === null: the previous
  // checkedAt is retained (never advanced to the wall clock).
  assert.equal(
    nextCheckedAt({ ...base, updatedAt: null, lastCheckedAt: 1_000_000 }),
    1_000_000,
    "null updatedAt (loading seed / failed revision) retains the last checkedAt",
  );
  // The SAME updatedAt as the projection's last observed confirmation is a
  // repeated revision (e.g. a re-fold of the same snapshot): no advance.
  assert.equal(
    nextCheckedAt({ ...base, lastUpdatedAt: 1_000_000, lastCheckedAt: 1_000_000 }),
    1_000_000,
    "an unchanged updatedAt retains the previous checkedAt",
  );

  // Within the 30 s throttle with unchanged data and a NEW updatedAt: retain
  // the previous timestamp so the projected PollResult stays stable.
  assert.equal(
    nextCheckedAt({
      ...base,
      updatedAt: 1_010_000,
      lastUpdatedAt: 1_000_000,
      lastCheckedAt: 1_000_000,
    }),
    1_000_000,
    "10 s after emission: throttle retains the old checkedAt",
  );
  assert.equal(
    nextCheckedAt({
      ...base,
      updatedAt: 1_029_999,
      lastUpdatedAt: 1_000_000,
      lastCheckedAt: 1_000_000,
    }),
    1_000_000,
    "29.999 s after emission: still throttled",
  );
  assert.equal(
    nextCheckedAt({
      ...base,
      updatedAt: 1_030_000,
      lastUpdatedAt: 1_000_000,
      lastCheckedAt: 1_000_000,
    }),
    1_030_000,
    "exactly 30 s elapses: the new confirmation timestamp is emitted",
  );
  assert.equal(
    nextCheckedAt({
      ...base,
      updatedAt: 1_031_000,
      lastUpdatedAt: 1_000_000,
      lastCheckedAt: 1_000_000,
    }),
    1_031_000,
    "31 s after emission: the new confirmation timestamp is emitted",
  );
  // A data change emits the NEW updatedAt immediately regardless of throttle.
  assert.equal(
    nextCheckedAt({
      ...base,
      updatedAt: 1_009_000,
      lastUpdatedAt: 1_000_000,
      dataChanged: true,
      lastCheckedAt: 1_000_000,
    }),
    1_009_000,
    "data change overrides the throttle and stamps the new updatedAt",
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

    // R2 P1-4: the singleton enforces the real 750 ms invalidation gap.
    // Wait past it so the recovery frame fires immediately instead of being
    // deferred onto the gap timer.
    await new Promise((resolve) => setTimeout(resolve, 780));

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

    assert.equal(appStore.getSnapshot(pollStoreKey(key)).revision, 3, "loading + first fold + confirmed-unchanged fold");
    assert.equal(state.last, firstResult, "the projected PollResult reference is reused");
    assert.equal(state.renders, rendersAfterFirst, "no extra React render for a 304-only confirmation");

    // R2 P1-4: wait out the singleton's 750 ms gap so the change frame is an
    // immediate read rather than a deferred gap-timer read.
    await new Promise((resolve) => setTimeout(resolve, 780));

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
    assert.deepEqual(appStore.getSnapshot(pollStoreKey(keyA)).data, { v: "A-1" }, "late A fold is rejected after release");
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

// ---------------------------------------------------------------------------
// PR #506 Round 2 surgical-fix regressions (Codex Mac24 R1 P1-1..P1-6).
// ---------------------------------------------------------------------------

test("R2 P1-5: checkedAt stays null on seed/loading/failed revisions and stamps only new confirmations", async () => {
  const key = uniqueKey("checked-fail");
  const T0 = 2_100_000_000_000;
  const T2 = T0 + 70_000;
  const clock = stubClock(T0);
  const loader = scriptedLoader<{ v: string }>();
  const state: ProbeState<{ v: string }> = { renders: 0, last: null };
  const config: ProbeConfig<{ v: string }> = {
    key,
    load: loader.load,
    intervalMs: 600_000,
    options: { checked: true, live: FLEET_TOPIC, initial: () => ({ v: "seed" }) },
  };
  const Probe = createProbe(config, state);
  const mounted = await mountProbe(Probe);
  try {
    // The one-time seed paints immediately but is NOT a server confirmation:
    // checkedAt is null even though the checked projection is active.
    assert.deepEqual(state.last?.data, { v: "seed" });
    assert.equal(state.last?.checkedAt ?? null, null, "paint seed never advances checkedAt");
    assert.equal(roleText(mounted.container, "checked"), "");
    assert.equal(loader.calls.length, 1, "mount retain starts the first read");

    // A failed first request 35 s later records the error but leaves
    // updatedAt null; checkedAt must remain null.
    clock.advance(35_000);
    loader.rejectNext(new Error("http-500-r2"));
    await miniSettle();
    assert.equal(state.last?.error, "http-500-r2");
    assert.equal(state.last?.checkedAt ?? null, null, "a failed request never stamps checkedAt");
    assert.equal(roleText(mounted.container, "checked"), "");

    // A real confirmation at T0+70s stamps checkedAt with the snapshot's
    // server updatedAt (the injected clock), not Date.now() at projection.
    clock.advance(35_000);
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loader.calls.length, 2);
    loader.resolveNext({ v: "confirmed" });
    await miniSettle();
    assert.deepEqual(state.last?.data, { v: "confirmed" });
    assert.equal(state.last?.checkedAt, T2, "first real confirmation stamps snapshot.updatedAt");
    assert.equal(roleText(mounted.container, "checked"), String(T2));

    // A later failure 35 s on leaves the last confirmed checkedAt intact and
    // keeps the last good data painted.
    clock.advance(35_000);
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loader.calls.length, 3);
    loader.rejectNext(new Error("http-503-r2"));
    await miniSettle();
    assert.equal(state.last?.error, "http-503-r2");
    assert.deepEqual(state.last?.data, { v: "confirmed" });
    assert.equal(state.last?.checkedAt, T2, "a later failure retains the previous checkedAt");
    assert.equal(roleText(mounted.container, "checked"), String(T2));
  } finally {
    clock.restore();
    await unmountProbe(mounted);
  }
});

test("R2 P1-3: a 401 body settling after abort rejects AbortError and never emits the unauthorized sync; live control does", async () => {
  const api = await import("../src/api.ts");
  const events: Array<{ kind: string }> = [];
  const unsubscribe = api.subscribeAuthSync((event) => {
    events.push(event as { kind: string });
  });

  // One controllable 401 response per read: json() stays pending until the
  // test resolves the body, so the abort can land mid-body-read.
  const bodyResolvers: Array<(body: unknown) => void> = [];
  const originalFetch = globalThis.fetch;
  const stubFetch = (): Promise<Response> =>
    new Promise<Response>((resolveFetch) => {
      let resolveBody: (body: unknown) => void = () => undefined;
      const body = new Promise<unknown>((resolve) => {
        resolveBody = resolve;
      });
      bodyResolvers.push(resolveBody);
      resolveFetch({
        status: 401,
        ok: false,
        headers: new Headers(),
        json: () => body,
        arrayBuffer: async () => new ArrayBuffer(0),
      } as unknown as Response);
    });
  globalThis.fetch = stubFetch as unknown as typeof fetch;

  try {
    // Case A: the poll's consumer unmounts / aborts while the 401 body is in
    // flight. The post-body currentness guard must throw AbortError before
    // readApi's fail builder calls reportUnauthorizedStatus(401).
    const aborted = new AbortController();
    const abortedRead = api.readApi(
      "/api/r2-p1-3-401-aborted",
      aborted.signal,
      (raw: unknown) => raw,
    );
    await miniSettle(); // fetch + response.json() parked on the deferred body
    aborted.abort();
    bodyResolvers[0]?.({ error: "unauthorized" });
    await assert.rejects(
      abortedRead,
      (error: unknown) => error instanceof DOMException && error.name === "AbortError",
    );
    await miniSettle();
    assert.equal(events.length, 0, "aborted 401 must not trigger the global unauthorized sync");

    // Case B (teeth/control): the same 401 with a live signal reaches the
    // fail builder and emits exactly one unauthorized event.
    const liveRead = api.readApi(
      "/api/r2-p1-3-401-live",
      new AbortController().signal,
      (raw: unknown) => raw,
    );
    await miniSettle();
    bodyResolvers[1]?.({ error: "unauthorized" });
    await assert.rejects(liveRead, /401/);
    await miniSettle();
    assert.equal(events.length, 1, "a live 401 still emits the unauthorized sync");
    assert.equal(events[0]?.kind, "unauthorized");
  } finally {
    globalThis.fetch = originalFetch;
    unsubscribe();
    appStore.resume();
  }
});

test("401 unauthorized sync suspends appStore and halts overview poll ticks until resumed", async () => {
  const api = await import("../src/api.ts");
  const loader = scriptedLoader<{ ok: boolean }>();
  const Probe = createProbe({ key: uniqueKey("unauth"), load: loader.load, intervalMs: 1_000, options: { live: ["overview"] } }, { renders: 0, last: null });
  const mounted = await mountProbe(Probe);
  try {
    assert.equal(loader.calls.length, 1);
    loader.resolveNext({ ok: true });
    await miniSettle();
    api.reportUnauthorizedStatus(401);
    assert.equal(appStore.isSuspended, true);
    appStore.invalidateTopics("overview");
    await miniSettle();
    assert.equal(loader.calls.length, 1, "suspended store ignores overview invalidations");
    appStore.resume();
    assert.deepEqual([appStore.isSuspended, loader.calls.length], [false, 2]);
  } finally {
    appStore.resume();
    await unmountProbe(mounted);
  }
});

test("R2 P1-1: poll: namespaces keep session deep-link keys disjoint from overview and /api/home", async () => {
  const loaderOverview = scriptedLoader<{ v: string }>();
  const loaderSessionOverview = scriptedLoader<{ v: string }>();
  const loaderSessionHome = scriptedLoader<{ v: string }>();
  const stateOverview: ProbeState<{ v: string }> = { renders: 0, last: null };
  const stateSessionOverview: ProbeState<{ v: string }> = { renders: 0, last: null };
  const stateSessionHome: ProbeState<{ v: string }> = { renders: 0, last: null };

  // The raw keys are exactly what App passes after the P1-1 App fix for the
  // routes #/sessions/overview and #/sessions/%2Fapi%2Fhome, plus a bare
  // "overview" board key. The hook adds the `poll:` layer.
  const ProbeOverview = createProbe(
    { key: "overview", load: loaderOverview.load, intervalMs: 600_000 },
    stateOverview,
  );
  const ProbeSessionOverview = createProbe(
    { key: "session:overview", load: loaderSessionOverview.load, intervalMs: 600_000 },
    stateSessionOverview,
  );
  const ProbeSessionHome = createProbe(
    { key: "session:/api/home", load: loaderSessionHome.load, intervalMs: 600_000 },
    stateSessionHome,
  );
  const Tree = () =>
    React.createElement(
      "div",
      { "data-tree": "r2-collision" },
      React.createElement(ProbeOverview),
      React.createElement(ProbeSessionOverview),
      React.createElement(ProbeSessionHome),
    );
  const mounted = await mountProbe(Tree);
  try {
    assert.equal(loaderOverview.calls.length, 1);
    assert.equal(loaderSessionOverview.calls.length, 1);
    assert.equal(loaderSessionHome.calls.length, 1);
    assert.ok(appStore.has("poll:overview"), "bare overview is namespaced");
    assert.ok(appStore.has("poll:session:overview"), "/sessions/overview key is namespaced");
    assert.ok(appStore.has("poll:session:/api/home"), "encoded /api/home detail is namespaced");
    // The pinned URL-backed Home resource at the bare path is untouched and
    // still indexed under its six topics.
    assert.ok(appStore.has("/api/home"), "the URL-backed /api/home entry exists");
    assert.ok(appStore.urlsForTopic("fleet").includes("/api/home"));

    // Kernel tooth: a same-key source-kind switch throws instead of silently
    // re-pointing the Home URL entry at a custom loader.
    assert.throws(
      () => appStore.register({ key: "/api/home", load: async () => null }),
      /already registered with a url source; switching it to a custom-load source is not allowed/,
    );
    assert.ok(appStore.urlsForTopic("fleet").includes("/api/home"), "the failed switch leaves topic index intact");

    loaderOverview.resolveNext({ v: "overview-value" });
    loaderSessionOverview.resolveNext({ v: "session-overview-value" });
    loaderSessionHome.resolveNext({ v: "session-home-value" });
    await miniSettle();
    assert.deepEqual(stateOverview.last?.data, { v: "overview-value" });
    assert.deepEqual(stateSessionOverview.last?.data, { v: "session-overview-value" });
    assert.deepEqual(stateSessionHome.last?.data, { v: "session-home-value" });
  } finally {
    await unmountProbe(mounted);
  }
});

test("R2 P1-2: a Suspense-discarded sibling render never registers; invalidation reaches only the committed probe", async () => {
  const keyA = uniqueKey("suspense-a");
  const keyB = uniqueKey("suspense-b");
  const loaderA = scriptedLoader<{ v: string }>();
  const loaderB = scriptedLoader<{ v: string }>();
  const stateA: ProbeState<{ v: string }> = { renders: 0, last: null };
  const ProbeA = createProbe(
    { key: keyA, load: loaderA.load, intervalMs: 600_000, options: { live: FLEET_TOPIC } },
    stateA,
  );
  // A thenable that never settles: B's render suspends forever and its commit
  // effects must never run.
  const neverResolves = new Promise<never>(() => undefined);
  function SuspendingB() {
    useStorePoll<{ v: string }>(keyB, loaderB.load, 600_000, { live: FLEET_TOPIC });
    throw neverResolves;
  }
  const Tree = () =>
    React.createElement(
      "div",
      null,
      React.createElement(ProbeA),
      React.createElement(
        React.Suspense,
        {
          fallback: React.createElement("div", { "data-role": "b-fallback" }, "B-fallback"),
        },
        React.createElement(SuspendingB),
      ),
    );
  const mounted = await mountProbe(Tree);
  try {
    assert.equal(roleText(mounted.container, "b-fallback"), "B-fallback", "the Suspense fallback paints");
    assert.equal(loaderB.calls.length, 0, "the uncommitted B render never starts a read");
    assert.equal(appStore.has(pollStoreKey(keyB)), false, "no ghost registration for the discarded B key");
    assert.equal(loaderA.calls.length, 1, "the committed sibling A mounted and read once");
    assert.equal(appStore.has(pollStoreKey(keyA)), true);

    // A live frame invalidates A's pending non-fresh mount read; the kernel
    // supersedes it with one fresh read. B must remain untouched.
    appStore.invalidateTopics(FLEET_TOPIC);
    assert.equal(loaderA.calls.length, 2, "invalidation reaches the committed A only");
    assert.equal(loaderB.calls.length, 0);
    assert.equal(appStore.has(pollStoreKey(keyB)), false);

    // Settle the stale mount read (arbitrated superseded), then the current
    // fresh read with the clean answer.
    loaderA.resolveNext({ v: "stale-mount" });
    await miniSettle();
    loaderA.resolveNext({ v: "A-ok" });
    await miniSettle();
    assert.deepEqual(stateA.last?.data, { v: "A-ok" }, "A's projection stores the clean fold");
    const dataTexts = mounted.container
      .findAll((element) => element.getAttribute("data-role") === "data")
      .map((element) => element.textContent);
    assert.ok(dataTexts.includes(JSON.stringify({ v: "A-ok" })), "A's committed row paints the clean answer");
    assert.equal(roleText(mounted.container, "b-fallback"), "B-fallback", "B stays suspended with no store footprint");
  } finally {
    await unmountProbe(mounted);
  }
});

test("R2 P1-6: ScorecardView has no module-level LAST_LOADED cache; resetData wipes scorecard poll data", async () => {
  const source = readFileSync(
    new URL("../src/components/scorecard/ScorecardView.tsx", import.meta.url),
    "utf8",
  );
  assert.equal(/const\s+LAST_LOADED\b/.test(source), false, "the module-level LAST_LOADED Map declaration is deleted");
  assert.equal(/LAST_LOADED\.(get|set|has|delete|clear)/.test(source), false, "no LAST_LOADED Map access remains");
  assert.ok(
    source.includes("useStorePoll<Loaded>("),
    "the scorecard polls through the unified useStorePoll hook",
  );
  assert.ok(
    source.includes(
      "async (signal) => ({ card: await fetchScorecard(query, signal), at_ms: Date.now() })",
    ),
    "the scorecard loader returns { card, at_ms } directly (no module cache write)",
  );
  // PR #506 R3 R2-5: the render-phase `lastLoaded` ref write was replaced by
  // an epoch-tagged state captured in a commit effect and gated on
  // useStoreResetCount, so a resetData epoch drops the prior card/seen/mission
  // immediately instead of repainting the previous user's data.
  assert.ok(
    source.includes("useStoreResetCount"),
    "ScorecardView subscribes to the store reset epoch",
  );
  assert.ok(
    source.includes("const resetCount = useStoreResetCount();"),
    "the reset epoch is read as resetCount",
  );
  assert.ok(
    source.includes("lastLoadedState"),
    "the kept card lives in epoch-tagged lastLoadedState",
  );
  assert.ok(
    source.includes("lastLoadedState.epoch === resetCount"),
    "the kept card is epoch-gated before reaching keptAnswer",
  );
  assert.equal(
    /const\s+lastLoaded\s*=\s*useRef/.test(source),
    false,
    "the component-local lastLoaded useRef is deleted (no render-phase ref cache)",
  );
  assert.equal(
    /if\s*\(scorecard\.data\)\s*lastLoaded\.current\s*=/.test(source),
    false,
    "no render-phase ref write of the newest card remains",
  );
  assert.ok(
    source.includes("seenState") && source.includes("seenState.epoch === resetCount"),
    "seen mission ids are epoch-tagged and gated to the current reset epoch",
  );
  // PR #506 R4 R3-3: the picked mission is cleared SYNCHRONOUSLY by an
  // epoch-tagged missionState derivation. The old passive
  // `useEffect(() => setMission(null), [resetCount])` let the first
  // post-reset commit still render mission=42 (and fire one extra
  // mission=42 poll); it must be gone, and the epoch-tagged state must
  // derive `mission` to null on a new epoch's very first render.
  assert.ok(
    source.includes("missionState") &&
      source.includes("missionState.epoch === resetCount"),
    "the picked mission lives in epoch-tagged missionState and is derived null across epochs",
  );
  assert.ok(
    /useState<\{ epoch: number; id: number \| null \}>\(\{\s*epoch: resetCount,\s*id: null,\s*\}\)/.test(
      source,
    ),
    "missionState initializes with the current reset epoch and a null id",
  );
  assert.equal(
    /useEffect\(\(\) => \{\s*setMission\(null\);\s*\}, \[resetCount\]\)/.test(source),
    false,
    "the passive setMission(null) reset effect is deleted (the first post-reset commit must already drop the old mission)",
  );

  // Behavioral tooth: a scorecard-shaped poll entry on the singleton is wiped
  // by the sign-out reset; with the module Map gone there is no second cache
  // that could repaint the previous user's card.
  const rawKey = uniqueKey("scorecard-r2");
  const storeKey = pollStoreKey(rawKey);
  const loader = scriptedLoader<{ card: { id: number }; at_ms: number }>();
  appStore.register<{ card: { id: number }; at_ms: number }>({
    key: storeKey,
    load: loader.load,
    intervalMs: 600_000,
  });
  const release = appStore.retain(storeKey);
  try {
    loader.resolveNext({ card: { id: 7 }, at_ms: 123 });
    await miniSettle();
    assert.deepEqual(appStore.getSnapshot(storeKey).data, { card: { id: 7 }, at_ms: 123 });
    appStore.resetData({ revalidate: false });
    await miniSettle();
    const wiped = appStore.getSnapshot(storeKey);
    assert.equal(wiped.data, null, "sign-out reset drops the scorecard data");
    assert.equal(wiped.status, "idle");
  } finally {
    release();
    appStore.resume();
  }
});

test("R2 P1-2 capacity: two new useStorePoll mounts in one commit both register+retain under a full retained cap", async () => {
  const fillerReleases: Array<() => void> = [];
  try {
    // Fill the singleton past its 64-entry cap with RETAINED custom-load
    // entries (all protected from LRU eviction), mirroring a long session
    // with many live boards.
    for (let i = 0; i < APP_STORE_MAX_ENTRIES + 4; i += 1) {
      const fillerKey = uniqueKey(`cap-fill-${i}`);
      appStore.register<null>({
        key: fillerKey,
        load: async () => null,
        intervalMs: 600_000,
      });
      fillerReleases.push(appStore.retain(fillerKey));
    }
    await miniSettle();

    const keyX = uniqueKey("cap-new-x");
    const keyY = uniqueKey("cap-new-y");
    const loaderX = scriptedLoader<{ v: string }>();
    const loaderY = scriptedLoader<{ v: string }>();
    const stateX: ProbeState<{ v: string }> = { renders: 0, last: null };
    const stateY: ProbeState<{ v: string }> = { renders: 0, last: null };
    const ProbeX = createProbe({ key: keyX, load: loaderX.load, intervalMs: 600_000 }, stateX);
    const ProbeY = createProbe({ key: keyY, load: loaderY.load, intervalMs: 600_000 }, stateY);
    // Both new hooks mount in ONE React commit (one root render, two children).
    const Tree = () =>
      React.createElement("div", null, React.createElement(ProbeX), React.createElement(ProbeY));
    const mounted = await mountProbe(Tree);
    try {
      assert.equal(loaderX.calls.length, 1, "X registered+retained and kicked despite the full cap");
      assert.equal(loaderY.calls.length, 1, "Y registered+retained and kicked in the same commit");
      assert.ok(appStore.has(pollStoreKey(keyX)), "X's namespaced entry survives");
      assert.ok(appStore.has(pollStoreKey(keyY)), "Y's namespaced entry survives");
      loaderX.resolveNext({ v: "X-ok" });
      loaderY.resolveNext({ v: "Y-ok" });
      await miniSettle();
      assert.deepEqual(stateX.last?.data, { v: "X-ok" });
      assert.deepEqual(stateY.last?.data, { v: "Y-ok" });
    } finally {
      await unmountProbe(mounted);
    }
  } finally {
    for (const release of fillerReleases) release();
  }
});

// ---------------------------------------------------------------------------
// PR #506 Round 3 surgical-fix regressions (Codex Mac24 R2 P1 edge cases).
// ---------------------------------------------------------------------------

/** Read every <option> value in a MiniDom tree (React may set the property
 *  or the attribute depending on the element). */
function optionValues(container: MiniElement): string[] {
  return container
    .findAll((element) => element.nodeName === "OPTION")
    .map((element) => {
      const propertyValue = (element as unknown as { value?: unknown }).value;
      return typeof propertyValue === "string" ? propertyValue : (element.getAttribute("value") ?? "");
    });
}

/** Browser-faithful current value of a MiniDom <select>: the value of the
 *  selected <option> (React marks it via the `selected` accessor, which
 *  emulates single-select sibling deselection), falling back to the first
 *  option as browsers do before an explicit selection. MiniDom's plain
 *  `select.value` data field is NOT written by react-dom's select commit
 *  (React only updates option selectedness), so reading it directly would
 *  report the test's manual assignment or the constructor default. */
function miniSelectValue(select: MiniElement): string {
  const options = select.findAll((element) => element.nodeName === "OPTION");
  const chosen =
    options.find((option) => (option as unknown as { selected?: boolean }).selected === true) ?? options[0];
  if (!chosen) return "";
  const propertyValue = (chosen as unknown as { value?: unknown }).value;
  return typeof propertyValue === "string" ? propertyValue : (chosen.getAttribute("value") ?? "");
}

/** Minimal Response-like surface the `Validated` read path consumes. */
interface R3FakeResponse {
  status: number;
  ok: boolean;
  headers: { get(name: string): string | null };
  json(): Promise<unknown>;
  arrayBuffer(): Promise<ArrayBuffer>;
  body: { cancel(): Promise<void> } | null;
}

function r3JsonResponse(payload: unknown, status = 200): R3FakeResponse {
  return {
    status,
    ok: status >= 200 && status < 300,
    headers: { get: () => null },
    json: async () => payload,
    arrayBuffer: async () => new ArrayBuffer(0),
    body: null,
  };
}

/** A fetch router for the real ScorecardView mount: every `/api/scorecard`
 *  read is parked on a controllable gate (in call order); fleet reads stay
 *  pending (the decisions section renders its loading placeholder); any other
 *  URL gets an empty JSON answer. Returns a restore handle. */
function installScorecardFetchRouter(): {
  calls: string[];
  scorecardGates: Array<{ resolve: (response: R3FakeResponse) => void }>;
  resolveScorecard: (index: number, payload: unknown) => void;
  restore: () => void;
} {
  const calls: string[] = [];
  const scorecardGates: Array<{ resolve: (response: R3FakeResponse) => void }> = [];
  const originalFetch = globalThis.fetch;
  const fetchStub = (async (input: unknown): Promise<R3FakeResponse> => {
    const url = String(typeof input === "string" ? input : (input as { url?: string }).url ?? input);
    calls.push(url);
    if (url === "/api/scorecard" || url.startsWith("/api/scorecard?")) {
      let resolve!: (response: R3FakeResponse) => void;
      const promise = new Promise<R3FakeResponse>((res) => {
        resolve = res;
      });
      scorecardGates.push({ resolve });
      return promise;
    }
    if (url.includes("/api/scorecard/fleet")) {
      // Parked for the whole test: FleetDecisions stays on its null placeholder.
      return new Promise<R3FakeResponse>(() => undefined);
    }
    return r3JsonResponse({});
  }) as unknown as typeof fetch;
  globalThis.fetch = fetchStub;
  return {
    calls,
    scorecardGates,
    resolveScorecard(index: number, payload: unknown): void {
      const gate = scorecardGates[index];
      if (!gate) throw new Error(`scorecard gate ${index} does not exist (have ${scorecardGates.length})`);
      gate.resolve(r3JsonResponse(payload));
    },
    restore(): void {
      globalThis.fetch = originalFetch;
    },
  };
}

/** A minimal but normalization-valid Scorecard raw payload carrying one
 *  mission scope (rich enough to render a ScopeCard when `rich`). */
function r3ScorecardFixture(missionId: number, rich: boolean): unknown {
  const t0 = 1_700_000_000_000;
  const missionDimensions = rich
    ? {
        throughput: { value: 12, n: 20, enough: true, landed: 12, open_hours: 3 },
        lead_time: { value: 4.5, n: 20, enough: true, p90: 9 },
        report_to_live: { value: 0.8, n: 20, enough: true, p90: 2, not_live: 2 },
        first_pass: { value: 0.9, n: 20, enough: true, first_pass: 18 },
        rework: { value: 1, n: 20, enough: true, send_backs: 1, by_verdict: {} },
        autonomy: { value: 2, n: 20, enough: true, interventions: 2, by_kind: {} },
        reliability: { value: 0, n: 20, enough: true, events: 0, by_kind: {} },
        cost: { value: 1234, n: 20, enough: true, tokens: 1234, by_model: {}, gate_ms: 5000, gate_ms_per_landed: 416 },
        gate_time: { value: 250, n: 20, enough: true, runs: 20, task_runs: 18, owner_runs: 2, total_ms: 5000, undecided_ms: 0, undecided_runs: 0 },
      }
    : {};
  return {
    since_ms: t0,
    until_ms: t0 + 7 * 86_400_000,
    previous_since_ms: t0 - 7 * 86_400_000,
    min_n: 5,
    settling: false,
    tokens_short: null,
    tokens_from_ms: null,
    owner_runs_from_ms: null,
    scopes: [
      { scope: "mission", mission: missionId, dimensions: missionDimensions, days: [] },
      { scope: "fleet", mission: null, dimensions: {}, days: [] },
    ],
  };
}

test("R3 R2-1(1): a discarded Suspense render of poll:B writes only its own Map key and never nulls mounted checked poll:A", async () => {
  const keyA = uniqueKey("r3-map-a");
  const keyB = uniqueKey("r3-map-b");
  const keyC = uniqueKey("r3-map-c");
  const T0 = 2_300_000_000_000;
  const clock = stubClock(T0);
  const loaderA = scriptedLoader<{ v: string }>();
  const loaderB = scriptedLoader<{ v: string }>();
  const loaderC = scriptedLoader<{ v: string }>();
  let lastPoll: PollResult<{ v: string }> | null = null;

  // One hook instance (one fiber) driven A -> suspended-B -> back-to-A.
  const controller: { mode: "A" | "B"; gateArmed: boolean } = { mode: "A", gateArmed: false };
  let resolveGate!: () => void;
  const gate = new Promise<void>((resolve) => {
    resolveGate = resolve;
  });

  function SwitchProbe() {
    const isA = controller.mode === "A";
    const key = isA ? keyA : keyB;
    const poll = useStorePoll<{ v: string }>(
      key,
      isA ? loaderA.load : loaderB.load,
      600_000,
      { checked: true },
    );
    lastPoll = poll;
    if (controller.gateArmed) throw gate;
    return React.createElement(
      "div",
      { "data-probe": "r3-switch" },
      React.createElement("span", { "data-role": "key" }, key),
      React.createElement(
        "span",
        { "data-role": "data" },
        poll.data === null || poll.data === undefined ? "none" : JSON.stringify(poll.data),
      ),
      React.createElement(
        "span",
        { "data-role": "checked" },
        poll.checkedAt === null || poll.checkedAt === undefined ? "" : String(poll.checkedAt),
      ),
    );
  }
  const Tree = () =>
    React.createElement(
      React.Suspense,
      { fallback: React.createElement("div", { "data-role": "b-fallback" }, "B-fallback") },
      React.createElement(SwitchProbe),
    );

  const mounted = await mountProbe(Tree);
  try {
    // A commits, confirms at the injected clock T0 and paints checkedAt T0.
    loaderA.resolveNext({ v: "A-ok" });
    await miniSettle();
    assert.equal(lastPoll?.checkedAt, T0, "A's first confirmation stamps T0");
    assert.equal(roleText(mounted.container, "checked"), String(T0), "A's checked row paints T0");
    assert.equal(roleText(mounted.container, "key"), keyA);

    // Switch the SAME hook instance to B; the B render runs the getter
    // (populating the per-key caches under poll:B) and then suspends, so the
    // render is discarded: Effect 1 never registers poll:B.
    controller.mode = "B";
    controller.gateArmed = true;
    mounted.root.render(React.createElement(Tree));
    await miniSettle();
    assert.equal(loaderB.calls.length, 0, "the discarded B render never starts a read");
    assert.equal(appStore.has(pollStoreKey(keyB)), false, "no poll:B registration from the discarded render");

    // An unrelated store notification (a throwaway retained entry C folds).
    const storeKeyC = pollStoreKey(keyC);
    appStore.register<{ v: string }>({ key: storeKeyC, load: loaderC.load, intervalMs: 600_000 });
    const releaseC = appStore.retain(storeKeyC);
    await miniSettle();
    loaderC.resolveNext({ v: "C-ok" });
    await miniSettle();
    releaseC();
    await miniSettle();

    // The committed A row must still show its T0 checkedAt after the
    // unrelated ping (the discarded B render must not have clobbered A's
    // projection cache).
    assert.equal(
      mounted.container.findAll((el) => el.getAttribute("data-role") === "checked")[0]?.textContent,
      String(T0),
      "mounted A's checkedAt stays T0 through the discarded B render and unrelated notification",
    );

    // Resolve the gate and switch back to A: the committed A projection is
    // read from its OWN Map entry and repaints T0. With the old single-cache
    // ref the discarded B render had overwritten the cache with B's fresh
    // null-checked projection, so this switch-back would paint an empty
    // checked row (the exact R2-1 regression).
    controller.gateArmed = false;
    controller.mode = "A";
    resolveGate();
    mounted.root.render(React.createElement(Tree));
    await miniSettle();
    assert.equal(roleText(mounted.container, "key"), keyA, "the tree is back on committed A");
    assert.equal(lastPoll?.checkedAt, T0, "A's projection cache entry survived and still carries T0");
    assert.equal(roleText(mounted.container, "checked"), String(T0), "A's checked row repaints T0 after switch-back");
    assert.deepEqual(lastPoll?.data, { v: "A-ok" }, "A's data is intact");
  } finally {
    clock.restore();
    await unmountProbe(mounted);
    appStore.resume();
  }
});

test("R3 R2-1(2): a discarded B key-render captures a pre-reset seed; after resetData the committing B registers null, never the stale seed", async () => {
  // The hook instance is FIRST committed on key A (so its refs survive the
  // later discarded B render — a suspended INITIAL mount discards the whole
  // hook state and could not exercise the memo across the discarded render).
  const keyA = uniqueKey("r3-seed-a");
  const keyB = uniqueKey("r3-seed-b");
  const loaderA = scriptedLoader<{ v: string }>();
  const loaderB = scriptedLoader<{ v: string }>();
  // The seed source is live: it yields a pre-reset seed first and null once
  // the reset epoch has wiped the (simulated) seed source.
  const seedHolder: { value: { v: string } | null } = { value: { v: "pre-reset-seed" } };
  const epochBefore = appStore.resetCount;
  let resolveGate!: () => void;
  const gate = new Promise<void>((resolve) => {
    resolveGate = resolve;
  });
  const controller: { mode: "A" | "B"; gateArmed: boolean } = { mode: "A", gateArmed: false };

  function SeedGateProbe() {
    const isA = controller.mode === "A";
    const key = isA ? keyA : keyB;
    const poll = useStorePoll<{ v: string }>(key, isA ? loaderA.load : loaderB.load, 600_000, {
      checked: false,
      // Only B carries the epoch-gated hydration thunk.
      initial: isA ? undefined : () => seedHolder.value,
    });
    if (controller.gateArmed) throw gate;
    return React.createElement(
      "div",
      { "data-role": "seed-row" },
      React.createElement("span", { "data-role": "seed-key" }, key),
      React.createElement(
        "span",
        { "data-role": "seed-data" },
        poll.data === null || poll.data === undefined ? "none" : JSON.stringify(poll.data),
      ),
    );
  }
  const Tree = () =>
    React.createElement(
      React.Suspense,
      { fallback: React.createElement("div", { "data-role": "b-fallback" }, "B-fallback") },
      React.createElement(SeedGateProbe),
    );

  const mounted = await mountProbe(Tree);
  try {
    // A is committed and confirms.
    assert.equal(roleText(mounted.container, "seed-key"), keyA);
    assert.equal(loaderA.calls.length, 1);
    loaderA.resolveNext({ v: "A-ok" });
    await miniSettle();
    assert.equal(roleText(mounted.container, "seed-data"), JSON.stringify({ v: "A-ok" }));

    // Switch the committed instance to B: the B render's getter memoizes the
    // pre-reset seed under the current reset epoch, then the render is
    // discarded by the gate (Effect 1 never registers poll:B).
    controller.mode = "B";
    controller.gateArmed = true;
    mounted.root.render(React.createElement(Tree));
    await miniSettle();
    assert.equal(loaderB.calls.length, 0, "the discarded B render never starts a read");
    assert.equal(appStore.has(pollStoreKey(keyB)), false, "no poll:B registration from the discarded render");

    // Reset epoch advances; the seed source is now empty (the initial thunk
    // would return null on re-evaluation).
    seedHolder.value = null;
    appStore.resetData({ revalidate: true });
    assert.equal(appStore.resetCount, epochBefore + 1, "resetData advances the reset epoch exactly once");
    await miniSettle(); // drain resetData's 0ms trailing A read

    // Release the gate and flush the retry with B still selected. The retry
    // getter must see the epoch mismatch on the memoized seed and re-run the
    // thunk (null); the committing Effect 1's register seed must be null.
    controller.gateArmed = false;
    resolveGate();
    mounted.root.render(React.createElement(Tree));
    await miniSettle();

    assert.equal(roleText(mounted.container, "seed-key"), keyB, "B is the committed key");
    assert.equal(loaderB.calls.length, 1, "committed B registered+retained and kicked its first read");
    const snapB = appStore.getSnapshot<{ v: string }>(pollStoreKey(keyB));
    assert.equal(snapB.data, null, "the kernel registered the epoch-1 null seed, not the pre-reset seed");
    assert.equal(roleText(mounted.container, "seed-data"), "none", "B's committed paint is null after the reset");
    assert.equal(
      mounted.container.textContent.includes("pre-reset-seed"),
      false,
      "the stale pre-reset seed never paints",
    );

    // The real server answer arrives in the new epoch.
    loaderB.resolveNext({ v: "B-answer" });
    await miniSettle();
    assert.equal(
      roleText(mounted.container, "seed-data"),
      JSON.stringify({ v: "B-answer" }),
      "B's real answer paints after the null seed",
    );
  } finally {
    await unmountProbe(mounted);
    appStore.resume();
  }
});

test("R4 R3-1: B's FIRST post-reset layout commit projects null via the reset epoch, never the stale revision-0 pre-reset seed", async () => {
  // Mirrors the R3 R2-1(2) suspended-seed-across-reset scenario, but adds a
  // useLayoutEffect commit log: the R3 projection cache had no reset epoch,
  // and both the pre-reset synthetic seed and the post-reset null synthetic
  // snapshot carry revision 0, so the 0===0 fast path returned the stale
  // pre-reset PollResult on B's very first post-reset COMMIT (the settled
  // assertions in R2-1(2) only observed the later effect-driven repaint).
  const keyA = uniqueKey("r4-layout-a");
  const keyB = uniqueKey("r4-layout-b");
  const loaderA = scriptedLoader<{ v: string }>();
  const loaderB = scriptedLoader<{ v: string }>();
  const seedHolder: { value: { v: string } | null } = { value: { v: "pre-reset-seed" } };
  const epochBefore = appStore.resetCount;
  let resolveGate!: () => void;
  const gate = new Promise<void>((resolve) => {
    resolveGate = resolve;
  });
  const controller: { mode: "A" | "B"; gateArmed: boolean } = { mode: "A", gateArmed: false };
  const layoutLog: Array<{ key: string; epoch: number; data: unknown }> = [];

  function SeedLayoutProbe() {
    const isA = controller.mode === "A";
    const key = isA ? keyA : keyB;
    const poll = useStorePoll<{ v: string }>(key, isA ? loaderA.load : loaderB.load, 600_000, {
      checked: false,
      // Only B carries the epoch-gated hydration thunk.
      initial: isA ? undefined : () => seedHolder.value,
    });
    // No dependency array: record the projected data of EVERY committed pass.
    React.useLayoutEffect(() => {
      layoutLog.push({ key, epoch: appStore.resetCount, data: poll.data });
    });
    if (controller.gateArmed) throw gate;
    return React.createElement(
      "div",
      { "data-role": "r4-seed-row" },
      React.createElement("span", { "data-role": "r4-seed-key" }, key),
      React.createElement(
        "span",
        { "data-role": "r4-seed-data" },
        poll.data === null || poll.data === undefined ? "none" : JSON.stringify(poll.data),
      ),
    );
  }
  const Tree = () =>
    React.createElement(
      React.Suspense,
      { fallback: React.createElement("div", { "data-role": "r4-b-fallback" }, "B-fallback") },
      React.createElement(SeedLayoutProbe),
    );

  const mounted = await mountProbe(Tree);
  try {
    // A is the committed hook instance and confirms.
    assert.equal(roleText(mounted.container, "r4-seed-key"), keyA);
    loaderA.resolveNext({ v: "A-ok" });
    await miniSettle();
    assert.equal(roleText(mounted.container, "r4-seed-data"), JSON.stringify({ v: "A-ok" }));

    // The discarded B render memoizes the pre-reset seed under epoch E.
    controller.mode = "B";
    controller.gateArmed = true;
    mounted.root.render(React.createElement(Tree));
    await miniSettle();
    assert.equal(loaderB.calls.length, 0, "the discarded B render never starts a read");
    assert.equal(appStore.has(pollStoreKey(keyB)), false, "no poll:B registration from the discarded render");

    // Reset advances the epoch and empties the seed source while B is still
    // suspended (so B's first commit happens only after the gate release).
    seedHolder.value = null;
    appStore.resetData({ revalidate: true });
    assert.equal(appStore.resetCount, epochBefore + 1, "resetData advances the reset epoch exactly once");
    await miniSettle();

    // Release the gate: B's FIRST committed layout pass is already in epoch
    // E+1 and must project the fresh null seed.
    controller.gateArmed = false;
    resolveGate();
    mounted.root.render(React.createElement(Tree));
    await miniSettle();

    const bLayouts = layoutLog.filter((entry) => entry.key === keyB);
    assert.ok(bLayouts.length >= 1, "B committed at least one layout pass after the gate release");
    const firstB = bLayouts[0];
    assert.equal(firstB.epoch, epochBefore + 1, "B's first layout commit is tagged with the post-reset epoch");
    assert.equal(
      firstB.data,
      null,
      "B's VERY FIRST post-reset layout commit sees null via the epoch-fresh projection, never the stale pre-reset seed",
    );
    assert.equal(
      layoutLog.some(
        (entry) =>
          entry.data !== null &&
          typeof entry.data === "object" &&
          (entry.data as { v?: string }).v === "pre-reset-seed",
      ),
      false,
      "no layout commit of any epoch paints the stale pre-reset seed",
    );
    assert.equal(roleText(mounted.container, "r4-seed-key"), keyB, "B is the committed key");
    assert.equal(roleText(mounted.container, "r4-seed-data"), "none", "B's committed paint is null after the reset");

    // The real server answer arrives in the new epoch.
    loaderB.resolveNext({ v: "B-answer" });
    await miniSettle();
    assert.equal(
      roleText(mounted.container, "r4-seed-data"),
      JSON.stringify({ v: "B-answer" }),
      "B's real answer paints after the null seed",
    );
  } finally {
    await unmountProbe(mounted);
    appStore.resume();
  }
});

test("R3 R2-5: real ScorecardView drops the prior epoch's card and mission 42 choices on resetData; mission 99 then arrives and 42 never returns", async () => {
  const { ScorecardView } = await import("../src/components/scorecard/ScorecardView.tsx");
  const router = installScorecardFetchRouter();
  const mounted = await mountProbe(() =>
    React.createElement(ScorecardView, { missions: null, health: null }),
  );
  const scorecardStoreKey = pollStoreKey("scorecard?since=7d");
  try {
    // Mount read #0: the default 7d window scorecard request is gated.
    await miniSettle();
    assert.equal(router.scorecardGates.length, 1, "the scorecard poll issued exactly one gated read on mount");
    assert.ok(
      router.calls.some((url) => url === "/api/scorecard?since=7d"),
      `the scorecard fetch uses the exact 7d query (calls: ${router.calls.join(", ")})`,
    );

    // User A's card: mission 42 with a rich (non-quiet) scope.
    router.resolveScorecard(0, r3ScorecardFixture(42, true));
    await miniSettle();
    assert.equal(router.scorecardGates.length, 1);
    let values = optionValues(mounted.container);
    assert.ok(values.includes("42"), `mission 42 is a scope choice after A loads (options: ${values.join("|")})`);
    assert.equal(values.filter((value) => value === "42").length, 2, "both desktop and mobile ScopeSelect list 42");
    assert.ok(
      /任务 #42|Mission #42/.test(mounted.container.textContent),
      "A's mission-42 card heading paints",
    );
    assert.ok(
      mounted.container.textContent.includes("正在加载评分卡…") === false,
      "the loading branch is gone once A's card paints",
    );

    // Auth/reset epoch while the post-reset revalidation read is pending.
    appStore.resetData({ revalidate: true });
    await miniSettle();

    // The reset re-kick issued read #1 (parked).
    assert.equal(router.scorecardGates.length, 2, "resetData revalidates the retained scorecard with a fresh read");

    // IMMEDIATE epoch drop: the loading branch returns and every 42 marker
    // (options in both selects + the card heading) is gone.
    assert.ok(
      mounted.container.textContent.includes("正在加载评分卡…"),
      "the scorecard loading text returns immediately after resetData",
    );
    values = optionValues(mounted.container);
    assert.equal(values.includes("42"), false, `mission 42 option vanished from choices after reset (options: ${values.join("|")})`);
    assert.equal(values.filter((value) => value !== "").length, 0, "both ScopeSelects hold only the All-scopes empty option");
    assert.equal(
      /任务 #42|Mission #42/.test(mounted.container.textContent),
      false,
      "A's mission-42 card/quiet marker is unmounted immediately after reset",
    );
    assert.equal(
      appStore.getSnapshot(scorecardStoreKey).data,
      null,
      "the kernel scorecard snapshot is wiped synchronously by resetData",
    );

    // User B's card (mission 99, quiet/minimal scope) arrives in the new epoch.
    router.resolveScorecard(1, r3ScorecardFixture(99, false));
    await miniSettle();
    await miniSettle();

    values = optionValues(mounted.container);
    assert.ok(values.includes("99"), `mission 99 becomes a choice after B loads (options: ${values.join("|")})`);
    assert.equal(values.filter((value) => value === "99").length, 2, "both ScopeSelects list 99");
    assert.equal(values.includes("42"), false, "mission 42 never merges back into the new epoch's seen/choices");
    assert.ok(
      /任务 #99|Mission #99/.test(mounted.container.textContent),
      "B's mission-99 marker paints",
    );
    assert.equal(
      /任务 #42|Mission #42/.test(mounted.container.textContent),
      false,
      "A's mission-42 card never repaints after B's answer",
    );
    const bSnapshot = appStore.getSnapshot<{ card?: { scopes?: Array<{ mission: number | null }> } }>(
      scorecardStoreKey,
    );
    const missionIds = (bSnapshot.data?.card?.scopes ?? []).map((scope) => scope.mission);
    assert.deepEqual(missionIds, [99, null], "the new epoch's store card carries only B's scopes");
  } finally {
    router.restore();
    await unmountProbe(mounted);
    appStore.resume();
  }
});

// ---------------------------------------------------------------------------
// PR #506 Round 4 surgical-fix regressions (Codex R3 CR micro-gaps).
// ---------------------------------------------------------------------------

/** Dispatch a bubbling `change` event at a MiniDom <select> the way a browser
 *  does (capture down the ancestor chain, then bubble back up through React's
 *  root listener). The select's own `value` property must already hold the
 *  wanted value: React's Select onChange wrapper reads `event.target.value`.
 *  Mirrors the proven `fire` helper in agentsConsoleRendered.test.ts. */
function fireSelectChange(target: MiniElement): void {
  const win = target.ownerDocument?.defaultView;
  if (!win) throw new Error("fireSelectChange: the target has no window");
  if (!target.isConnected) throw new Error("fireSelectChange: the select is not in the document");
  let stopped = false;
  const event: MiniEvent = {
    type: "change",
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
}

test("R4 R3-3: real ScorecardView clears mission 42 on the FIRST post-reset commit (epoch state) and logs no mission=42 refetch after reset", async () => {
  const { ScorecardView } = await import("../src/components/scorecard/ScorecardView.tsx");
  const router = installScorecardFetchRouter();

  // Manual mount (same MiniDom + createRoot path as mountProbe) so the layout
  // probe closes over the root container and records the committed select
  // values/options on EVERY layout pass.
  installMiniDom();
  const container = document.body.appendChild(document.createElement("div")) as unknown as MiniElement;
  const root = createRoot(container as unknown as Element);
  interface MissionLayoutEntry {
    epoch: number;
    values: string[];
    optionSets: string[][];
  }
  const layoutLog: MissionLayoutEntry[] = [];
  function MissionLayoutProbe() {
    // Subscribe the PROBE itself to the reset epoch: the wrapper re-renders
    // (and its layout effect re-records the committed selectors) on the same
    // reset commit that re-renders the real ScorecardView, while the pick
    // interaction is proven through the loader call log below.
    const epoch = useStoreResetCount();
    React.useLayoutEffect(() => {
      const selects = container.findAll((el) => el.nodeName === "SELECT");
      layoutLog.push({
        epoch,
        values: selects.map((el) => miniSelectValue(el)),
        optionSets: selects.map((el) => optionValues(el)),
      });
    });
    return React.createElement(ScorecardView, { missions: null, health: null });
  }
  root.render(React.createElement(MissionLayoutProbe));
  await miniSettle();

  try {
    // Mount read #0: the default all-scopes 7d scorecard is gated.
    assert.equal(router.scorecardGates.length, 1, "the scorecard poll issued exactly one gated read on mount");
    assert.ok(
      router.calls.some((url) => url === "/api/scorecard?since=7d"),
      `the default query is the exact 7d all-scopes URL (calls: ${router.calls.join(", ")})`,
    );

    // Mission 42's rich card arrives and populates both ScopeSelect choices.
    router.resolveScorecard(0, r3ScorecardFixture(42, true));
    await miniSettle();
    await miniSettle();
    let values = optionValues(container);
    assert.ok(values.includes("42"), `mission 42 is a scope choice after A loads (options: ${values.join("|")})`);
    assert.equal(values.filter((value) => value === "42").length, 2, "both desktop and mobile ScopeSelect list 42");

    // The user picks mission 42 in the desktop select through a real change
    // event (MiniDom has no input dispatch otherwise).
    let selects = container.findAll((el) => el.nodeName === "SELECT");
    assert.equal(selects.length, 2, "the desktop and mobile ScopeSelect both render");
    const desktopSelect = selects[0] as MiniElement & { value: string };
    desktopSelect.value = "42";
    fireSelectChange(desktopSelect);
    await miniSettle();
    await miniSettle();

    assert.ok(
      router.calls.some((url) => url === "/api/scorecard?mission=42&since=7d"),
      `selecting mission 42 issues the mission=42 query (calls: ${router.calls.join(", ")})`,
    );
    assert.equal(router.scorecardGates.length, 2, "the mission=42 poll is the second gated scorecard read");
    assert.ok(
      appStore.has(pollStoreKey("scorecard?mission=42&since=7d")),
      "the hook committed the mission=42 key (the select change reached the epoch-tagged state)",
    );
    const pickedSelects = container.findAll((el) => el.nodeName === "SELECT");
    assert.equal(
      miniSelectValue(pickedSelects[0]),
      "42",
      "the desktop select's browser-effective committed value is 42 after the pick",
    );
    assert.equal(
      miniSelectValue(pickedSelects[1]),
      "42",
      "the mobile select's browser-effective committed value is 42 after the pick",
    );

    // Reset epoch while mission 42 is selected and its read is still parked.
    // Slice the call log and layout log at this boundary.
    const epochAtReset = appStore.resetCount;
    const callsBeforeReset = router.calls.length;
    appStore.resetData({ revalidate: true });
    await miniSettle();
    await miniSettle();

    const firstPostResetIndex = layoutLog.findIndex((entry) => entry.epoch === epochAtReset + 1);
    assert.ok(firstPostResetIndex >= 0, "a post-reset layout commit was recorded");
    const firstPostReset = layoutLog[firstPostResetIndex];
    assert.deepEqual(
      firstPostReset.values,
      ["", ""],
      "the VERY FIRST post-reset commit renders both selects at All-scopes",
    );
    assert.ok(
      firstPostReset.optionSets.every((options) => !options.includes("42")),
      `42 is absent from both selectors' options on the first post-reset commit (${JSON.stringify(firstPostReset.optionSets)})`,
    );
    const postResetLayouts = layoutLog.slice(firstPostResetIndex);
    assert.ok(
      postResetLayouts.every(
        (entry) =>
          entry.values.every((value) => value !== "42") &&
          entry.optionSets.every((options) => !options.includes("42")),
      ),
      "no post-reset layout commit keeps mission 42 selected or listed before the new card answers",
    );

    // (b) Loader call log: ZERO mission=42 request after the reset; the
    // post-reset revalidation uses the mission=null / all-scopes query.
    const callsAfterReset = router.calls.slice(callsBeforeReset);
    assert.equal(
      callsAfterReset.some((url) => url.includes("mission=42")),
      false,
      `no mission=42 fetch is issued after reset (post-reset calls: ${callsAfterReset.join(", ")})`,
    );
    assert.ok(
      callsAfterReset.some((url) => url === "/api/scorecard?since=7d"),
      `the post-reset request uses mission=null/all scopes (post-reset calls: ${callsAfterReset.join(", ")})`,
    );

    // The settled DOM agrees: the loading branch returns and every 42 marker
    // (options in both selects) is gone.
    assert.ok(
      container.textContent.includes("正在加载评分卡…"),
      "the scorecard loading text returns immediately after reset",
    );
    values = optionValues(container);
    assert.equal(values.includes("42"), false, `mission 42 option vanished after reset (options: ${values.join("|")})`);
  } finally {
    router.restore();
    root.unmount();
    await miniSettle();
    appStore.resume();
  }
});

test("nextFreshness (issue #622): one read's freshness, apart from the stream, stable across 304 ticks", () => {
  const read = { hasData: false, dataChanged: false, error: null as string | null, updatedAt: null as number | null };
  const pending = nextFreshness(null, read);
  assert.deepEqual(pending, { kind: "pending" });
  assert.equal(nextFreshness(pending, read), pending, "the same object while nothing changed");
  const seeded = nextFreshness(pending, { ...read, hasData: true });
  assert.deepEqual(seeded, { kind: "stale_cached", lastConfirmedAtMs: null });
  const fresh = nextFreshness(seeded, { ...read, hasData: true, dataChanged: true, updatedAt: 1_000 });
  assert.deepEqual(fresh, { kind: "live_fresh", confirmedAtMs: 1_000 });
  // A "not modified" answer moves updatedAt, not the freshness object.
  assert.equal(nextFreshness(fresh, { ...read, hasData: true, updatedAt: 2_000 }), fresh);
  const changed = nextFreshness(fresh, { ...read, hasData: true, dataChanged: true, updatedAt: 3_000 });
  assert.deepEqual(changed, { kind: "live_fresh", confirmedAtMs: 3_000 });
  // /api/features answers 500: this read failed, the confirmed copy stays.
  const failed = nextFreshness(changed, { ...read, hasData: true, error: "HTTP 500", updatedAt: 3_000 });
  assert.deepEqual(failed, { kind: "subscription_failed", reason: "HTTP 500", lastConfirmedAtMs: 3_000 });
  assert.equal(nextFreshness(failed, { ...read, hasData: true, error: "HTTP 500", updatedAt: 3_000 }), failed);
  const neverRead = nextFreshness(null, { ...read, error: "HTTP 500" });
  assert.deepEqual(neverRead, { kind: "subscription_failed", reason: "HTTP 500", lastConfirmedAtMs: null });
});
