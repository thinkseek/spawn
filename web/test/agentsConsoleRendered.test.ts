// The Agents console as react-dom renders it under `node --test`, against a
// terminal host that holds an answer back for as long as a test says. Each
// test is one way an action went wrong, or could, in exactly that wait
// (PR #297, review R3). What a pure test of the action chain cannot see is
// here: the commit phase a ref or a cleanup runs in, and what a click does
// while an earlier request is still out.
//
// Nothing is added to web/package.json for it (the dependency set check-web
// guards): `react`, `react-dom` and `typescript` are in web/node_modules
// already, the DOM is the stand-in below, and two module hooks let node load
// the view's `.tsx` files. One file, because node runs every `.ts` under
// test/ as a test file of its own.

import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { registerHooks } from "node:module";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import type { TuiAction, TuiChoice, TuiSnapshot } from "../src/agentRuntime.ts";
import type { AgentStatus } from "../src/agentStatus.ts";
import type { FleetRead } from "../src/agentRoster.ts";
import type { FleetAgent } from "../src/fleet.ts";

// ---------------------------------------------------------------------------
// A DOM small enough to read, and just large enough for react-dom to render
// the console into: a tree of nodes, attributes, listeners, and events that
// travel capture-then-bubble. No layout, no CSS, no parser.
// ---------------------------------------------------------------------------

type Listener = (event: MiniEvent) => void;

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
  #listeners = new Map<string, Set<Listener>>();

  addEventListener(type: string, listener: Listener, options?: boolean | { capture?: boolean }): void {
    const key = listenerKey(type, options);
    const set = this.#listeners.get(key) ?? new Set<Listener>();
    set.add(listener);
    this.#listeners.set(key, set);
  }

  removeEventListener(type: string, listener: Listener, options?: boolean | { capture?: boolean }): void {
    this.#listeners.get(listenerKey(type, options))?.delete(listener);
  }

  /** Call the listeners of one phase. */
  deliver(event: MiniEvent, capture: boolean): void {
    for (const listener of [...(this.#listeners.get(`${event.type}:${capture}`) ?? [])]) {
      listener(event);
    }
  }
}

function listenerKey(type: string, options?: boolean | { capture?: boolean }): string {
  const capture = typeof options === "boolean" ? options : Boolean(options?.capture);
  return `${type}:${capture}`;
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

  get firstChild(): MiniNode | null {
    return this.childNodes[0] ?? null;
  }

  get lastChild(): MiniNode | null {
    return this.childNodes[this.childNodes.length - 1] ?? null;
  }

  get nextSibling(): MiniNode | null {
    const siblings = this.parentNode?.childNodes ?? [];
    return siblings[siblings.indexOf(this) + 1] ?? null;
  }

  /** True while this node hangs off the document, as in a browser. */
  get isConnected(): boolean {
    let node: MiniNode = this;
    while (node.parentNode) node = node.parentNode;
    return node.nodeType === 9;
  }

  contains(other: MiniNode | null): boolean {
    for (let node = other; node; node = node.parentNode) {
      if (node === this) return true;
    }
    return false;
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

const HTML_NAMESPACE = "http://www.w3.org/1999/xhtml";
/** Elements whose `value` react-dom reads and writes as a property. */
const VALUE_TAGS = new Set(["input", "textarea", "select", "option"]);

class MiniElement extends MiniNode {
  tagName: string;
  namespaceURI: string;
  style: Record<string, unknown> = {
    setProperty(this: Record<string, unknown>, name: string, value: string) {
      this[name] = value;
    },
  };
  #attributes = new Map<string, string>();
  // Declared for react-dom's `parentNode.onclick === null` check.
  onclick: unknown = null;
  // An own data property on purpose: react-dom then installs no value
  // tracker, so a test that assigns `value` and fires `input` reaches
  // `onChange` exactly as typing does.
  value?: string;

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
    if (VALUE_TAGS.has(tag)) this.value = "";
  }

  setAttribute(name: string, value: unknown): void {
    this.#attributes.set(name, String(value));
    // An <option>'s value is its attribute; <select> reads it as a property.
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

  removeAttributeNS(_namespace: string | null, name: string): void {
    this.removeAttribute(name);
  }

  /** The `data-*` attributes by their camelCase names, as in a browser. */
  get dataset(): Record<string, string> {
    const data: Record<string, string> = {};
    for (const [name, value] of this.#attributes) {
      if (!name.startsWith("data-")) continue;
      data[name.slice(5).replace(/-([a-z])/g, (_, letter: string) => letter.toUpperCase())] = value;
    }
    return data;
  }

  /** What a <select> offers react-dom: its <option> descendants, in order. */
  get options(): MiniElement[] {
    return this.findAll((element) => element.nodeName === "OPTION");
  }

  focus(): void {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }

  blur(): void {
    if (this.ownerDocument?.activeElement === this) {
      this.ownerDocument.activeElement = this.ownerDocument.body;
    }
  }

  /** Every descendant element `accept` takes, in document order. */
  findAll(accept: (element: MiniElement) => boolean): MiniElement[] {
    return descendantElements(this).filter(accept);
  }

  /** The one descendant element `accept` takes; throws on none or several. */
  find(what: string, accept: (element: MiniElement) => boolean): MiniElement {
    const found = this.findAll(accept);
    if (found.length !== 1) throw new Error(`expected one ${what}, found ${found.length}`);
    return found[0];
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

/** The selectors react-dom looks its hoisted `<style>` elements up with, and
 * no others: `tag[name]`, `tag[name="value"]`, `tag[name~="value"]`, joined by
 * commas. Anything else throws instead of matching wrongly. */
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
  // react-dom probes `"oninput" in document` to choose the native input event.
  oninput: unknown = null;

  constructor() {
    super(9, "#document", null);
    this.documentElement = this.appendChild(this.createElement("html"));
    this.head = this.documentElement.appendChild(this.createElement("head"));
    this.body = this.documentElement.appendChild(this.createElement("body"));
    this.activeElement = this.body;
  }

  createElement(tag: string): MiniElement {
    return new MiniElement(tag, HTML_NAMESPACE, this);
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

/** Timers that never keep the test process alive: the console polls on
 * intervals, and a test that ends must not wait for them. */
function unrefTimer<A extends unknown[]>(start: (...args: A) => NodeJS.Timeout) {
  return (...args: A) => start(...args).unref();
}

class MiniWindow extends MiniEventTarget {
  document: MiniDocument;
  /** The event being dispatched; react-dom reads its type to rank the update. */
  event: MiniEvent | undefined = undefined;
  // react-dom walks into iframes with `instanceof win.HTMLIFrameElement`.
  HTMLIFrameElement = class HTMLIFrameElement {};
  // react-dom gates its native composition plugin on
  // `canUseCompositionEvent = canUseDOM && "CompositionEvent" in window`;
  // without the constructor it never dispatches onCompositionStart/End and
  // the draft's 50 ms post-composition commit window could not be exercised.
  // The plain event objects `fire` builds carry every field the handlers read.
  CompositionEvent = class CompositionEvent {};
  location = { href: "http://console.test/", search: "", hash: "" };
  history = { replaceState() {} };
  localStorage = new MiniStorage();
  sessionStorage = new MiniStorage();
  setTimeout = unrefTimer(setTimeout);
  setInterval = unrefTimer(setInterval);
  clearTimeout = clearTimeout;
  clearInterval = clearInterval;

  constructor(document: MiniDocument) {
    super();
    this.document = document;
    document.defaultView = this;
  }

  getSelection(): { toString(): string } {
    return { toString: () => "" };
  }
}

/** Put a fresh window and document where browser code looks for them. */
function installMiniDom(): MiniWindow {
  const window = new MiniWindow(new MiniDocument());
  for (const [name, value] of Object.entries({
    window,
    document: window.document,
    localStorage: window.localStorage,
    sessionStorage: window.sessionStorage,
  })) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  return window;
}

/** Dispatch `type` at `target` the way a browser does: down the ancestors
 * (capture), then back up (bubble), with `window.event` set meanwhile. */
function fire(target: MiniElement, type: string, init: Record<string, unknown> = {}): MiniEvent {
  const window = target.ownerDocument?.defaultView;
  if (!window) throw new Error("fire: the target has no window");
  if (!target.isConnected) throw new Error(`fire: the ${type} target is not in the document`);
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
  path.push(window);
  window.event = event;
  try {
    for (const node of [...path].reverse()) {
      if (!stopped) node.deliver(event, true);
    }
    for (const node of path) {
      if (!stopped) node.deliver(event, false);
    }
  } finally {
    window.event = undefined;
  }
  return event;
}

// ---------------------------------------------------------------------------
// Loading the view: its `.tsx` files, and react's shipped build
// ---------------------------------------------------------------------------

// The build that ships. Set before react is first imported, below.
process.env.NODE_ENV = "production";

const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

registerHooks({
  // The bundler's rule for `import "./x"`: the file may be x.ts or x.tsx.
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
  // node strips types by itself, but knows no JSX.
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

const window = installMiniDom();
const document = window.document;

// ---------------------------------------------------------------------------
// The terminal host: `fetch`, answered from here
// ---------------------------------------------------------------------------

const guardOfTurn = (turn: number) => `0x${turn.toString(16).padStart(16, "0")}`;

function snapshotOf(address: string, turn: number): TuiSnapshot {
  return {
    address,
    cols: 80,
    rows: 24,
    live_state: { state: "live", pid: 4242 },
    title: "shell",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: false,
      styled_lines: [`screen after ${turn} action(s)`],
    },
    plain_lines: [`screen after ${turn} action(s)`],
    agent: "claude",
    agent_status: "idle",
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: guardOfTurn(turn),
  };
}

/** A blocked Claude-Code-style question menu whose trailing footer carries
 * the explicit `Select with numbers [1-N]…` grammar (R2 Case A). */
function footerMenuSnapshot(address: string, turn: number, count = 3): TuiSnapshot {
  const choices: TuiChoice[] = Array.from({ length: count }, (_, i) => ({
    index: i + 1,
    label: `Option ${i + 1}`,
    selected: i === 0,
    line_index: 1 + i,
  }));
  const lines = [
    "Which action do you want?",
    ...choices.map((choice) => `${choice.selected ? "❯" : " "} ${choice.index}. ${choice.label}`),
    "",
    `Select with numbers [1-${count}]. Then Enter to submit or Escape to cancel:`,
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "question",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** A clean contiguous arrow-navigated numbered menu 1..=3 in line order
 * with exactly one selected anchor and no digit footer (R3 Case B happy
 * path: the R2 fixture additionally carried a mixed glyph row, which the R3
 * strict contract now rejects — see `mixedGlyphMenuSnapshot`). */
function arrowMenuSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: 3, label: "Gamma", selected: false, line_index: 3 },
  ];
  const lines = ["Pick a backend:", "❯ 1. Alpha", "  2. Beta", "  3. Gamma"];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "menu",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** The R2 wire shape: a 1..=3 arrow menu PLUS one unnumbered glyph-only
 * row the Rust parser emits with `index: null`. Under the R3 strict Case B
 * contract the whole menu fails closed (every choice disabled with the
 * drawer-guidance tooltip). */
function mixedGlyphMenuSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: 3, label: "Gamma", selected: false, line_index: 3 },
    { index: null, label: "glyph-only row", selected: false, line_index: 4 },
  ];
  const lines = [
    "Pick a backend:",
    "❯ 1. Alpha",
    "  2. Beta",
    "  3. Gamma",
    "  ◆ glyph-only row",
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "menu",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** A live `[1-2]` footer with a stray transcript row `3. Run diagnostics`
 * above the question. R3 P1-1a: the footer is authoritative; the stray row
 * is rendered disabled and its click must never fall through to Case B. */
function strayFooterSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 3, label: "Run diagnostics", selected: false, line_index: 0 },
    { index: 1, label: "Option 1", selected: true, line_index: 2 },
    { index: 2, label: "Option 2", selected: false, line_index: 3 },
  ];
  const lines = [
    "3. Run diagnostics",
    "Which action do you want?",
    "❯ 1. Option 1",
    "  2. Option 2",
    "",
    "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:",
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "question",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

function discoveredTerminal(address: string) {
  return {
    address,
    machine: null,
    name: `worker-${address}`,
    origin: {
      kind: "spawn_managed",
      owner_session: "sess-1",
      terminal_name: `spawn-${address}`,
      workspace: "/repo",
    },
    state: { state: "live", pid: 4242 },
    cwd: "/repo",
    title: "shell",
    argv: ["claude"],
    labels: {},
    cols: 80,
    rows: 24,
    agent: "claude",
    agent_status: "idle",
    turn: 0,
    keep: false,
  };
}

/** One item of a terminal's persistent queue, as the server lists it. */
function queueItemOf(address: string, id: number, text: string) {
  return {
    id,
    terminal_address: address,
    agent_id: "claude",
    session_id: "sess-1",
    managed_session_id: null,
    idempotency_key: `key-${id}`,
    mode: "auto",
    text,
    position: id,
    status: "queued" as "queued" | "delivered",
    principal: "operator",
    revision: 1,
    error: null,
    created_at_ms: 1,
    updated_at_ms: 1,
    claimed_at_ms: null,
    lease_ms: 30_000,
    delivered_at_ms: null as number | null,
  };
}

type QueueDelivery = "dispatch" | "drain" | "promote";

function answer(status: number, body: unknown, read: () => void = () => undefined) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => null },
    async json() {
      read();
      return body;
    },
    async arrayBuffer() {
      return new ArrayBuffer(0);
    },
  };
}

function guardOfAction(action: TuiAction): string | undefined {
  if (action.action === "send_keys") return action.expected_guard;
  if (action.action === "send_text" && action.policy.kind === "only_if") {
    return action.policy.expected_guard;
  }
  return undefined;
}

/** Answers that wait until the test lets them go, each for one terminal. */
function gate() {
  let waiting: Array<{ address: string; resolve: () => void }> = [];
  return {
    get waiting(): number {
      return waiting.length;
    },
    /** Resolves on release; rejects as `fetch` does if the request is aborted,
     * and then waits no longer. */
    wait(address: string, signal: AbortSignal | null | undefined): Promise<void> {
      return new Promise<void>((resolve, reject) => {
        const held = { address, resolve };
        waiting.push(held);
        signal?.addEventListener("abort", () => {
          waiting = waiting.filter((other) => other !== held);
          reject(new DOMException("aborted", "AbortError"));
        });
      });
    },
    /** Let go of the answers for `address`, or of all of them. With `one`:
     * of exactly one, the request for `address` that arrived first or last. */
    release(address?: string, one?: "oldest" | "newest") {
      const matching = waiting.filter((held) => address === undefined || held.address === address);
      const released =
        one === undefined ? matching : matching.slice(...(one === "oldest" ? [0, 1] : [-1]));
      if (one !== undefined && released.length !== 1) {
        throw new Error(`release: no answer for ${address} is waiting`);
      }
      waiting = waiting.filter((held) => !released.includes(held));
      for (const held of released) held.resolve();
    },
  };
}

/** A terminal host with one guard per terminal. Every action a terminal takes
 * moves its guard; a guarded action carrying any other guard gets the
 * server's 409. A queue request that delivers (a dispatch, a drain, a
 * promote) is an action in both respects. A dispatch is kept under its
 * idempotency key, as spawn-cli's `dispatch_queue` keeps it: the same key
 * with the same terminal, mode and text is a replay that delivers nothing,
 * with any other it is a 409, and both are decided before the guard is
 * looked at. The test can hold screen reloads and action answers back. */
function terminalHost(addresses: readonly string[]) {
  const turns = new Map(addresses.map((address) => [address, 0]));
  const queues = new Map(addresses.map((address) => [address, [] as Array<ReturnType<typeof queueItemOf>>]));
  let queueIds = 0;
  const keys = new Map<
    string,
    { address: string; mode: string; text: string; item: ReturnType<typeof queueItemOf> }
  >();
  const snapshots = gate();
  const lists = gate();
  const answers = gate();
  const host = {
    /** Every action POST that reached the host, in arrival order. */
    actions: [] as Array<{ address: string; action: TuiAction; status: number }>,
    /** Every delivering queue POST that reached the host, in arrival order. */
    deliveries: [] as Array<{
      address: string;
      request: QueueDelivery;
      body: { expected_guard?: string; force?: boolean; text?: string; key?: string; mode?: string };
      status: number;
    }>,
    /** Put one item into a terminal's persistent queue, waiting to be delivered. */
    enqueue(address: string, text: string) {
      queues.get(address)?.push(queueItemOf(address, (queueIds += 1), text));
    },
    /** What happened, in order: the host's own entries and the test's marks. */
    timeline: [] as string[],
    /** When set, the snapshot route answers this factory instead of the
     * turn-based default; return null to fall back to `snapshotOf`. Lets R2
     * races present a footer menu at turn 0 and a cleared screen at turn >=1. */
    snapshotFor: null as null | ((address: string, turn: number) => TuiSnapshot | null),
    holdingSnapshots: false,
    /** While true, a held reload carries the screen as it was when the
     * request arrived: the host read it then, and the answer is late on its
     * way back. While false it is read on release. */
    answeringOnArrival: false,
    /** Screen reloads waiting for `releaseSnapshots`. */
    get heldSnapshots(): number {
      return snapshots.waiting;
    },
    /** While true, a read of a terminal's queue is answered on arrival and
     * its answer is held. */
    holdingQueueLists: false,
    get heldQueueLists(): number {
      return lists.waiting;
    },
    /** Let every held queue list go, and hold no more of them; with `one`,
     * only the one of `address` that arrived first, and the holding goes on. */
    releaseQueueLists(address?: string, one?: "oldest") {
      if (one === undefined) host.holdingQueueLists = false;
      lists.release(address, one);
    },
    /** While true, an action or a delivering queue request is taken at once
     * and its answer is held. */
    holdingActions: false,
    /** While true, the next dispatch finds its key already kept for another
     * request, as after a request from elsewhere. The key stays kept. */
    keyTakenElsewhere: false,
    /** Terminals whose screen answers 404 for now. */
    gone: new Set<string>(),
    /** Terminals whose screen answers 503 for now: there, but not readable. */
    unreadable: new Set<string>(),
    /** While set, the terminal discovery (`/api/agents`) answers this
     * status, with a server's raw words. */
    discoveryFails: null as number | null,
    /** What the discovery lists when set; else every terminal, live. */
    listed: null as unknown[] | null,
    guard: (address: string) => guardOfTurn(turns.get(address) ?? 0),
    guardAfter: guardOfTurn,
    conflicts: () => [...host.actions, ...host.deliveries].filter((sent) => sent.status === 409).length,
    /** Answer every held reload with the screen as it is now, and hold no
     * more of them. With an address: only that terminal's held reloads, and
     * the holding goes on. */
    releaseSnapshots(address?: string) {
      if (address === undefined) host.holdingSnapshots = false;
      snapshots.release(address);
    },
    /** Answer one held reload of `address`, the one whose request arrived
     * first or last; the others stay held. */
    releaseSnapshot(address: string, one: "oldest" | "newest") {
      snapshots.release(address, one);
    },
    /** Somebody else acts on `address`: its screen moves, and its guard. */
    actElsewhere(address: string) {
      turns.set(address, (turns.get(address) ?? 0) + 1);
    },
    releaseActions() {
      host.holdingActions = false;
      answers.release();
    },
    async fetch(url: string, init: RequestInit = {}) {
      const { pathname } = new URL(url, "http://console.test");
      if (pathname === "/api/agents") {
        if (host.discoveryFails !== null) {
          return answer(host.discoveryFails, { error: "herdr-core: connection refused (os error 111)" });
        }
        const agents = host.listed ?? addresses.map(discoveredTerminal);
        return answer(200, { agents, count: agents.length });
      }
      const [, address, endpoint, rest = ""] =
        /^\/api\/agents\/([^/]+)\/([a-z]+)((?:\/[a-z0-9]+)*)$/.exec(pathname) ?? [];
      const turn = turns.get(decodeURIComponent(address ?? ""));
      if (turn === undefined) return answer(404, { error: "no such terminal" });
      if (endpoint === "snapshot") {
        const read = () => {
          if (host.gone.has(address)) return answer(404, { error: "terminal not found" });
          if (host.unreadable.has(address)) {
            host.timeline.push(`snapshot of ${address} -> 503`);
            return answer(503, { error: "terminal host unavailable" });
          }
          return answer(
            200,
            host.snapshotFor?.(address, turns.get(address) ?? 0) ??
              snapshotOf(address, turns.get(address) ?? 0),
            () => host.timeline.push(`snapshot of ${address} read`),
          );
        };
        const readOnArrival = host.answeringOnArrival ? read() : null;
        if (host.holdingSnapshots) {
          await snapshots.wait(address, init.signal);
          host.timeline.push(`reload of ${address} released`);
        }
        return readOnArrival ?? read();
      }
      if (endpoint === "queue") {
        const items = queues.get(address) ?? [];
        const waiting = items.filter((item) => item.status === "queued");
        const edited = init.method === "PATCH" ? /^\/(\d+)$/.exec(rest) : null;
        if (edited) {
          const item = items.find((queued) => queued.id === Number(edited[1]));
          if (item === undefined) return answer(404, { error: "no such queue item" });
          item.text = (JSON.parse(String(init.body)) as { text: string }).text;
          item.revision += 1;
          host.timeline.push(`PATCH ${address} queue item ${item.id}`);
          const saved = answer(200, { item: { ...item } });
          if (host.holdingActions) await answers.wait(address, init.signal);
          return saved;
        }
        if (init.method !== "POST") {
          const listed = answer(200, { address, count: waiting.length, queued_count: waiting.length, items: waiting });
          if (host.holdingQueueLists) await lists.wait(address, init.signal);
          return listed;
        }
        const promoted = /^\/(\d+)\/promote$/.exec(rest);
        const request: QueueDelivery | null =
          rest === "" ? "dispatch" : rest === "/drain" ? "drain" : promoted ? "promote" : null;
        if (request === null) return answer(404, { error: "no such queue request" });
        const body = JSON.parse(String(init.body ?? "{}")) as (typeof host.deliveries)[number]["body"];
        if (host.keyTakenElsewhere && request === "dispatch" && body.key !== undefined) {
          host.keyTakenElsewhere = false;
          keys.set(body.key, {
            address,
            mode: "auto",
            text: "a prompt sent from elsewhere",
            item: queueItemOf(address, 999, "a prompt sent from elsewhere"),
          });
        }
        const kept = request === "dispatch" && body.key !== undefined ? keys.get(body.key) : undefined;
        if (kept !== undefined) {
          const replay = kept.address === address && kept.mode === body.mode && kept.text === (body.text ?? "");
          host.deliveries.push({ address, request, body, status: replay ? 200 : 409 });
          host.timeline.push(`POST ${address} queue ${request} -> ${replay ? "200 replayed" : "409 key"}`);
          if (!replay) {
            return answer(409, {
              error: `idempotency key ${JSON.stringify(body.key)} already used for item ${kept.item.id} on terminal ${kept.address} (mode ${kept.mode})`,
            });
          }
          if (host.holdingActions) await answers.wait(address, init.signal);
          return answer(200, {
            item: kept.item,
            replayed: true,
            dispatched: kept.item.status === "delivered",
            delivery: null,
            interrupt: null,
          });
        }
        const status = body.expected_guard !== undefined && body.expected_guard !== guardOfTurn(turn) ? 409 : 200;
        host.deliveries.push({ address, request, body, status });
        host.timeline.push(`POST ${address} queue ${request} -> ${status}`);
        if (status === 409) {
          return answer(409, {
            error: `guard_mismatch: expected ${body.expected_guard}, got ${guardOfTurn(turn)}`,
          });
        }
        if (request === "dispatch") {
          host.enqueue(address, body.text ?? "");
          if (body.key !== undefined) {
            keys.set(body.key, {
              address,
              mode: body.mode ?? "",
              text: body.text ?? "",
              item: items[items.length - 1],
            });
          }
        }
        const item =
          request === "dispatch"
            ? items[items.length - 1]
            : request === "drain"
              ? waiting[0]
              : items.find((queued) => queued.id === Number(promoted?.[1]));
        if (item === undefined) return answer(200, { drained: false, reason: "empty", item: null, delivery: null });
        // Delivered at once: the terminal's screen moves, as after an action.
        turns.set(address, turn + 1);
        item.status = "delivered";
        item.delivered_at_ms = 2;
        if (host.holdingActions) await answers.wait(address, init.signal);
        return request === "drain"
          ? answer(200, { drained: true, reason: null, item, delivery: null })
          : answer(200, { item, replayed: false, dispatched: true, delivery: null, interrupt: null });
      }
      if (endpoint === "action" && init.method === "POST") {
        const action = JSON.parse(String(init.body)) as TuiAction;
        const expected = guardOfAction(action);
        const status = expected !== undefined && expected !== guardOfTurn(turn) ? 409 : 200;
        host.actions.push({ address, action, status });
        host.timeline.push(`POST ${address} ${action.action} -> ${status}`);
        if (status === 200) turns.set(address, turn + 1);
        if (host.holdingActions) await answers.wait(address, init.signal);
        if (status === 409) {
          return answer(409, {
            error: `guard_mismatch: expected ${expected}, got ${guardOfTurn(turn)}`,
          });
        }
        if (action.action === "send_text") {
          return answer(200, { outcome_kind: "text_sent", status: "working", turn: turn + 1 });
        }
        if (action.action === "interrupt") {
          return answer(200, {
            outcome_kind: "interrupted",
            outcome: { outcome: "stopped" },
            key_sent: "ctrl+c",
          });
        }
        return answer(200, { outcome_kind: "keys_sent", status: "idle", turn: turn + 1 });
      }
      // The events stream and everything else: not part of these tests.
      return answer(503, { error: "not served by the test host" });
    },
  };
  return host;
}

type TerminalHost = ReturnType<typeof terminalHost>;

// ---------------------------------------------------------------------------
// Mounting and driving the view
// ---------------------------------------------------------------------------

const React = await import("react");
const { createRoot } = await import("react-dom/client");
const { AgentsConsoleView } = await import("../src/components/agents/AgentsConsoleView.tsx");
const consoleHelpers = await import("../src/components/agents/agentConsoleHelpers.ts");

/** Let React and every answered request run to a standstill. React's
 * scheduler works in `setImmediate` turns here; promises settle in between. */
async function settle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}

/** React's scheduler gives one task 5 ms before it hands the thread back. */
const SCHEDULER_FRAME_MS = 5;

function spendSchedulerFrame(): void {
  const until = performance.now() + 2 * SCHEDULER_FRAME_MS;
  while (performance.now() < until) {
    // Busy on purpose: the time has to pass inside the running task.
  }
}

interface MountedConsole {
  container: MiniElement;
  /** The terminal screen Direct Keyboard captures in. */
  viewport(): MiniElement;
  button(label: string): MiniElement;
  /** The sidebar's entry for one terminal; a click selects it. */
  terminal(address: string): MiniElement;
  field(ariaLabel: string): MiniElement;
  click(element: MiniElement): Promise<void>;
  /** A keydown inside the viewport. */
  press(key: string, modifiers?: { ctrlKey?: boolean; shiftKey?: boolean }): Promise<MiniEvent>;
  /** Replace a field's text, as typing does. */
  type(element: MiniElement, text: string): Promise<void>;
  /** Navigate away from the console, as a route change that is no click does
   * (a request that came back, a timer). `inCommit` runs in the layout phase
   * of the commit that removes the console: its DOM is gone and its layout
   * cleanups have run, its passive cleanups have not. The commit then outlasts
   * the scheduler's frame, as rendering the next page does, so React hands the
   * thread back before the passive cleanups: whatever `inCommit` let loose
   * runs in exactly that gap. */
  leave(inCommit: () => void): Promise<void>;
  unmount(): Promise<void>;
}

/** What the page hands the console besides its terminal host: the log's
 * agents (`/api/fleet`), and where an agent with no terminal here opens. */
interface ConsoleContext {
  fleet?: FleetRead;
  onOpenAgent?: (sessionId: string) => void;
}

/** Render the console for `address` and wait for its first screen. */
async function mountConsole(
  host: TerminalHost,
  address: string | null,
  context: ConsoleContext = {},
): Promise<MountedConsole> {
  Object.defineProperty(globalThis, "fetch", { value: host.fetch, configurable: true, writable: true });
  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);

  // The console's passive cleanups stop its polling; the first of them marks
  // the moment they ran.
  const removeListener = document.removeEventListener.bind(document);
  let cleanupMarked = false;
  document.removeEventListener = (type, listener, options) => {
    if (type === "visibilitychange" && !cleanupMarked) {
      cleanupMarked = true;
      host.timeline.push("passive cleanup");
    }
    removeListener(type, listener, options);
  };

  let hide: (inCommit: () => void) => void = () => undefined;
  function Shell() {
    const [selected, setSelected] = React.useState<string | null>(address);
    const [leaving, setLeaving] = React.useState<{ inCommit: () => void } | null>(null);
    hide = (inCommit) => setLeaving({ inCommit });
    React.useLayoutEffect(() => {
      if (!leaving) return;
      leaving.inCommit();
      spendSchedulerFrame();
    }, [leaving]);
    return leaving
      ? null
      : React.createElement(AgentsConsoleView, {
          role: { kind: "operator" },
          selectedAddress: selected,
          onSelectAddress: setSelected,
          ...context,
        });
  }

  root.render(React.createElement(Shell));
  await settle();

  const mounted: MountedConsole = {
    container,
    viewport: () =>
      container.find("terminal screen", (element) => element.getAttribute("role") === "group"),
    button: (label) =>
      container.find(
        `button "${label}"`,
        (element) => element.nodeName === "BUTTON" && element.textContent.trim() === label,
      ),
    terminal: (name) =>
      container.find(
        `terminal "${name}" in the sidebar`,
        (element) =>
          element.nodeName === "BUTTON" &&
          element.parentNode?.nodeName === "LI" &&
          element.textContent.includes(`worker-${name}`),
      ),
    field: (ariaLabel) =>
      container.find(
        `field "${ariaLabel}"`,
        (element) => element.getAttribute("aria-label") === ariaLabel,
      ),
    async click(element) {
      if (element.hasAttribute("disabled")) throw new Error("click: the control is disabled");
      fire(element, "click", { button: 0, relatedTarget: null, movementX: 0, movementY: 0 });
      await settle();
    },
    async press(key, modifiers = {}) {
      const event = fire(mounted.viewport(), "keydown", { key, ...modifiers });
      await settle();
      return event;
    },
    async type(element, text) {
      element.value = text;
      fire(element, "input");
      await settle();
    },
    async leave(inCommit) {
      hide(inCommit);
      await settle();
    },
    async unmount() {
      root.unmount();
      await settle();
      document.body.removeChild(container);
      document.removeEventListener = removeListener;
    },
  };
  return mounted;
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

const DIRECT_KEYBOARD_OFF = "直接键盘已关闭";
const SEND_CHORDS = "发送按键";
const CHORD_DRAFT = "自定义按键序列";
const REFRESH = "刷新";
const INTERRUPT = "中断";
/** The streamlined workbench's single draft and unified send button. */
const DRAFT_LABEL = "给代理的指令";
const SEND_BUTTON = "发送";
/** The unified intent selector's direct TUI text path. */
const INTENT_DIRECT = "直发";
/** The collapsible guarded keys / takeover drawer toggle. */
const KEYS_DRAWER_TOGGLE = "终端按键 / 接管";
/** The workbench's screen check: deliveries carry the screen's guard. */
const QUEUE_EXPECTED_GUARD = "仅画面未变时送达";
const QUEUE_DRAIN = "立即发送下一条";
const QUEUE_PROMOTE = "插队直发";

/** The banner, and the reason on every control it disables: why nothing
 * guarded is sent, and both ways back. */
const STALE_AFTER_ACTION =
  /^上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：带 Guard 的动作未发送。请等待下一次快照刷新，或点击「刷新」后重试。$/;
/** Direct Keyboard's notice of the same state, with the keys it cost. */
const staleKeys = (unsent: number) =>
  new RegExp(
    `^上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：${unsent} 个按键未发送。请等待下一次快照刷新，或点击「刷新」后重新输入。$`,
  );
const STALE_KEYBOARD_HINT = /按键暂不发送，仅 Ctrl\+C（中断）可用。请等待下一次快照刷新，或点击「刷新」。/;

const interrupts = (host: TerminalHost) =>
  host.actions.filter((sent) => sent.action.action === "interrupt");
/** What the console says in its regions of one ARIA role, in document order:
 * `alert` is a failed composer action, `status` a result or a Direct Keyboard
 * notice. */
const said = (view: MountedConsole, role: "alert" | "status") =>
  view.container.findAll((element) => element.getAttribute("role") === role).map((element) => element.textContent);
/** The guard the workbench's guarded controls are bound to right now, or
 * null while it withholds one (the workbench names it as a data attribute;
 * the operator sees a plain "checked against this screen" instead). */
const boundGuard = (view: MountedConsole): string | null => {
  const holders = view.container.findAll((element) => element.hasAttribute("data-bound-guard"));
  assert.ok(holders.length <= 1, "one workbench");
  return holders[0]?.getAttribute("data-bound-guard") ?? null;
};
/** True when `control` is disabled and says the guard is stale as its reason. */
const disabledAsStale = (control: MiniElement) =>
  control.hasAttribute("disabled") && STALE_AFTER_ACTION.test(control.getAttribute("title") ?? "");
/** The `send_keys` POSTs that carried exactly `keys`. */
const chords = (host: TerminalHost, ...keys: string[]) =>
  host.actions.filter(
    (sent) => sent.action.action === "send_keys" && sent.action.keys.join(" ") === keys.join(" "),
  );

/** Open the compact Keys / Take over drawer when its chord body is not
 * mounted. The default test screen is idle with no choices, so the drawer
 * starts collapsed; the helper is idempotent for tests that open it twice. */
async function openKeysDrawer(view: MountedConsole): Promise<void> {
  const toggle = view.button(KEYS_DRAWER_TOGGLE);
  if (toggle.getAttribute("aria-expanded") !== "true") {
    await view.click(toggle);
  }
}

/** Switch the unified composer to the direct guarded TUI text path. */
async function chooseDirectIntent(view: MountedConsole): Promise<void> {
  await view.click(view.button(INTENT_DIRECT));
}

/** The unified send button, stable across its `发送中…` submitting label. */
function sendButton(view: MountedConsole): MiniElement {
  return view.container.find(
    "unified composer send button",
    (element) => element.nodeName === "BUTTON" && element.hasAttribute("data-composer-send"),
  );
}

/** A rendered TUI choice button, addressed by its exact `aria-label`
 * (the visible text also carries the `[n]` / ❯ prefixes). */
function choiceButton(view: MountedConsole, label: string): MiniElement {
  return view.container.find(
    `choice "${label}"`,
    (element) =>
      element.nodeName === "BUTTON" && element.getAttribute("aria-label") === label,
  );
}

/** One of the console's two `role="radiogroup"` controls by its aria-label. */
function radioGroup(view: MountedConsole, ariaLabel: string): MiniElement {
  return view.container.find(
    `radiogroup "${ariaLabel}"`,
    (element) =>
      element.getAttribute("role") === "radiogroup" &&
      element.getAttribute("aria-label") === ariaLabel,
  );
}

/** A radio button inside a radiogroup by its `data-radio-value`. */
function radioByValue(group: MiniElement, value: string): MiniElement {
  return group.find(
    `radio "${value}"`,
    (element) =>
      element.getAttribute("role") === "radio" &&
      element.getAttribute("data-radio-value") === value,
  );
}

/** React assigns `tabIndex` as a property in the Mini-DOM (an expando);
 * fall back to the attribute if a build sets it that way. */
function tabIndexOf(element: MiniElement): number {
  const property = (element as unknown as { tabIndex?: unknown }).tabIndex;
  if (typeof property === "number") return property;
  const attribute = element.getAttribute("tabindex");
  return attribute === null ? -1 : Number(attribute);
}

/** The textarea the unified composer drafts into. */
function draftField(view: MountedConsole): MiniElement {
  return view.field(DRAFT_LABEL);
}

test("a Ctrl+C queued behind a reload reaches nobody once the console's unmount has committed", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // A key goes out; the reload of the screen it left is still on its way.
  host.holdingSnapshots = true;
  await view.press("a");
  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [{ action: "send_keys", keys: ["a"], expected_guard: host.guardAfter(0) }],
  );
  assert.equal(host.heldSnapshots, 1, "the key's reload is held");

  // Ctrl+C is typed ahead: it waits for that reload.
  const ctrlC = await view.press("c", { ctrlKey: true });
  assert.equal(ctrlC.defaultPrevented, true, "Direct Keyboard took the Ctrl+C");
  assert.equal(host.actions.length, 1, "and holds it back until the reload lands");

  // The operator leaves. The reload lands after the commit that removed the
  // viewport and before the console's passive cleanups.
  const viewport = view.viewport();
  await view.leave(() => {
    assert.equal(viewport.isConnected, false, "the commit has removed the viewport");
    host.timeline.push("unmount committed");
    host.releaseSnapshots();
  });

  assert.deepEqual(
    host.timeline.slice(host.timeline.indexOf("unmount committed")),
    ["unmount committed", "reload of t1 released", "snapshot of t1 read", "passive cleanup"],
    "the reload was answered and read inside the window, and nothing was sent in it",
  );
  assert.deepEqual(interrupts(host), [], "no interrupt reaches the terminal the operator left");
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a composer chord waiting behind a reload is not sent once the console's unmount has committed", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  host.holdingSnapshots = true;
  await view.press("a");
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "the chord waits behind the key's reload");

  await view.leave(() => {
    host.timeline.push("unmount committed");
    host.releaseSnapshots();
  });

  assert.deepEqual(
    host.timeline.slice(host.timeline.indexOf("unmount committed")),
    ["unmount committed", "reload of t1 released", "snapshot of t1 read", "passive cleanup"],
    "the chord's turn came inside the window, and it was not sent",
  );
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a composer chord waiting behind a reload is not sent once the operator has selected another terminal", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  host.holdingSnapshots = true;
  await view.press("a");
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "the chord waits behind the key's reload");

  // The operator selects t2, whose first screen is still on its way when
  // t1's reload lands and the chord's turn comes: the newest screen the
  // console holds is still t1's.
  await view.click(view.terminal("t2"));
  assert.equal(host.heldSnapshots, 2, "t1's reload and t2's first screen");
  host.releaseSnapshots("t1");
  await settle();
  assert.equal(host.heldSnapshots, 1, "t2's screen is still held");
  assert.deepEqual(
    host.actions.map((sent) => sent.address),
    ["t1"],
    "the chord clicked for t1 reaches neither terminal",
  );

  host.releaseSnapshots();
  await settle();
  assert.match(view.container.textContent, /guard 0x0000000000000000/, "t2's screen is on show");
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a composer chord waiting behind a reload stays unsent when the operator selects another terminal and comes back", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  host.holdingSnapshots = true;
  await view.press("a");
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "the chord waits behind the key's reload");

  // t1 -> t2 -> t1, each a selection of its own, while t1's reload is out.
  // The chord was clicked in a selection that has ended.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.equal(host.actions.length, 1);

  // The reload lands with t1 selected again, and the chord's turn comes.
  host.timeline.push("back on t1");
  host.releaseSnapshots();
  await settle();
  assert.deepEqual(chords(host, "down"), [], "the chord from the ended selection is not sent");
  assert.equal(host.actions.length, 1);
  assert.ok(
    host.timeline.slice(host.timeline.indexOf("back on t1")).includes("snapshot of t1 read"),
    "t1's screen was reloaded with t1 selected",
  );
  assert.equal(boundGuard(view), host.guardAfter(1), "and is on show");

  // The t1 -> t2 -> t1 round trip cleared the drawer's manual override (the
  // R2 lifecycle resets it on a terminal switch); reopen it in this selection.
  await openKeysDrawer(view);

  // The composer is free, and a chord clicked in this selection goes out.
  assert.equal(view.button("down").hasAttribute("disabled"), false);
  await view.click(view.button("down"));
  assert.deepEqual(chords(host, "down"), [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a guarded composer chord waiting behind a reload that fails is not sent on the guard from before the action", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // A key moves the guard; the composer's chord waits behind its reload.
  host.holdingSnapshots = true;
  await view.press("a");
  assert.equal(host.guard("t1"), host.guardAfter(1));
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "the chord waits behind the key's reload");
  assert.equal(view.button("down").hasAttribute("disabled"), true, "and the composer with it");

  // The reload fails: the console still holds the guard from before the key.
  host.unreadable.add("t1");
  host.releaseSnapshots();
  await settle();
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"), "the reload was answered 503");
  assert.deepEqual(chords(host, "down"), [], "the chord is not sent on the old guard");
  assert.equal(host.conflicts(), 0, "so there is no 409");
  assert.equal(host.actions.length, 1);
  assert.equal(view.button(INTERRUPT).hasAttribute("disabled"), false, "the composer is free again");
  assert.equal(said(view, "alert").length, 1, "and says why nothing was sent");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);

  // While the screen stays unreadable the guard is on show as what it is: the
  // old guard is gone from the composer, and every guarded control is
  // disabled with the reason. A key typed into the screen is refused, and
  // says so in its own notice.
  assert.equal(boundGuard(view), null);
  assert.ok(disabledAsStale(view.button("down")), "the chord cannot be clicked again");
  assert.equal(view.field(CHORD_DRAFT).hasAttribute("disabled"), true);
  await view.press("b");
  assert.equal(host.actions.length, 1, "nothing guarded leaves on the old guard");
  assert.deepEqual(said(view, "status").filter((text) => staleKeys(1).test(text)).length, 1, "the key's notice");
  assert.match(view.container.textContent, STALE_KEYBOARD_HINT);

  // What reads no screen is not held back: Ctrl+C interrupts, and is taken.
  await view.press("c", { ctrlKey: true });
  assert.deepEqual(interrupts(host), [
    { address: "t1", action: { action: "interrupt", timeout_ms: 5_000 }, status: 200 },
  ]);
  assert.equal(host.guard("t1"), host.guardAfter(2));

  // Its reload failed too, so the guard is as stale as before and the alert
  // stays. The screen is readable again and a refresh lands: the alert and
  // the key's notice go with the stale guard, nobody has to dismiss them, and
  // a guarded chord goes out on the guard both actions left.
  assert.equal(host.timeline.filter((entry) => entry === "snapshot of t1 -> 503").length, 2);
  assert.equal(said(view, "alert").length, 1);
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), [], "the refresh cleared the alert");
  assert.deepEqual(said(view, "status").filter((text) => /尚未刷新成功/.test(text)), [], "and the key's notice");
  assert.doesNotMatch(view.container.textContent, STALE_KEYBOARD_HINT);
  assert.equal(boundGuard(view), host.guardAfter(2));
  assert.equal(view.button("down").hasAttribute("title"), false);
  await view.click(view.button("down"));
  assert.deepEqual(chords(host, "down"), [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(2) },
      status: 200,
    },
  ]);
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(said(view, "alert"), []);
  await view.unmount();
});

test("Direct Keyboard keys dropped behind their own failed reload say why, cost no request, and come back with a refresh", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // A key is out; two more are typed ahead behind its reload.
  host.holdingSnapshots = true;
  await view.press("a");
  await view.press("b");
  await view.press("Enter");
  assert.equal(host.actions.length, 1, "b and Enter wait behind a's reload");

  // That reload is answered 503. The two keys were typed for a screen nobody
  // has seen: they are dropped, not sent on the guard from before `a`.
  host.unreadable.add("t1");
  host.releaseSnapshots();
  await settle();
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));
  assert.equal(host.actions.length, 1, "no request for the dropped keys");
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(
    said(view, "status").filter((text) => staleKeys(2).test(text)).length,
    1,
    "the notice says how many keys, why, and how to get going again",
  );
  assert.match(view.container.textContent, STALE_KEYBOARD_HINT);
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);

  // The next poll fails as well: nothing changes, and a key typed now costs
  // no request either.
  await view.click(view.button(REFRESH));
  await view.press("c");
  assert.equal(host.actions.length, 1);
  assert.deepEqual(said(view, "status").filter((text) => staleKeys(1).test(text)).length, 1);

  // A refresh that lands clears the notice and the hint, and keys go out on
  // the guard `a` left.
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "status").filter((text) => /尚未刷新成功/.test(text)), []);
  assert.doesNotMatch(view.container.textContent, STALE_KEYBOARD_HINT);
  assert.deepEqual(said(view, "alert"), []);
  await view.press("d");
  assert.deepEqual(host.actions[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["d"], expected_guard: host.guardAfter(1) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("the last Direct Keyboard key of a burst loses nothing when its reload fails: no notice, the stale guard still shows", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  host.unreadable.add("t1");
  await view.press("a");
  assert.equal(host.actions.length, 1);
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));
  assert.deepEqual(said(view, "status").filter((text) => /未发送/.test(text)), [], "no key was lost");
  assert.match(view.container.textContent, STALE_KEYBOARD_HINT);
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  await view.unmount();
});

test("a guarded Persistent Queue dispatch is never sent on the guard from before an answered action", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));
  await view.type(view.field(DRAFT_LABEL), "run the tests");
  const draft = view.field(DRAFT_LABEL);
  /** Ctrl+Enter in the draft: the dispatch, whatever its button says. */
  const submitFromDraft = async () => {
    fire(draft, "keydown", { key: "Enter", ctrlKey: true });
    await settle();
  };

  // A key moves the guard and its reload is answered 503.
  host.unreadable.add("t1");
  await view.press("a");
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));

  // "Expected Guard" cannot be chosen now, and says why.
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  assert.ok(disabledAsStale(view.button(QUEUE_EXPECTED_GUARD)));
  assert.equal(view.button(SEND_BUTTON).hasAttribute("disabled"), false, "an unguarded dispatch is still on offer");

  // Chosen before the action instead: once the screen reads again, a refresh
  // brings the guard back and the option with it.
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button(QUEUE_EXPECTED_GUARD));
  assert.equal(view.button(QUEUE_EXPECTED_GUARD).getAttribute("aria-checked"), "true");

  // A second key, and the same failed reload, with "Expected Guard" chosen:
  // the dispatch is disabled with the reason, and Ctrl+Enter, which does not
  // go through the button, sends nothing either.
  host.unreadable.add("t1");
  await view.press("b");
  assert.equal(host.guard("t1"), host.guardAfter(2));
  assert.ok(disabledAsStale(view.button(SEND_BUTTON)));
  await submitFromDraft();
  assert.deepEqual(host.deliveries, [], "no dispatch left on the guard from before the key");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  assert.equal(draft.value, "run the tests", "the draft is kept for the retry");

  // After a refresh that lands, the dispatch goes out on the current guard.
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), []);
  assert.equal(view.button(SEND_BUTTON).hasAttribute("disabled"), false);
  assert.equal(view.button(SEND_BUTTON).hasAttribute("title"), false);
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.deepEqual(
    { ...host.deliveries[0], body: { ...host.deliveries[0].body, key: undefined, mode: undefined } },
    {
      address: "t1",
      request: "dispatch",
      body: { text: "run the tests", expected_guard: host.guardAfter(2), key: undefined, mode: undefined },
      status: 200,
    },
  );
  assert.equal(host.guard("t1"), host.guardAfter(3), "delivered at once");

  // The reload behind a key is still on its way: the render shows the guard
  // from before the key and the button is enabled. The dispatch binds its
  // guard when it leaves, finds it withheld, and is not sent.
  await view.type(draft, "and again");
  host.holdingSnapshots = true;
  await view.press("c");
  assert.equal(host.heldSnapshots, 1);
  assert.equal(view.button(SEND_BUTTON).hasAttribute("disabled"), false);
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1, "no dispatch on the guard from before the key");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  // The reload lands: the alert goes, and the same click now delivers.
  host.releaseSnapshots();
  await settle();
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].body.expected_guard, host.guardAfter(4));
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(host.conflicts(), 0, "no request ever carried a guard the terminal had left");
  await view.unmount();
});

test("a guarded queue drain or promote is never sent on the guard from before an answered action, nor unguarded in its place", async () => {
  const host = terminalHost(["t1"]);
  host.enqueue("t1", "first queued prompt");
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));
  await view.click(view.button(QUEUE_EXPECTED_GUARD));
  assert.equal(view.button(QUEUE_DRAIN).hasAttribute("disabled"), false);
  assert.equal(view.button(QUEUE_PROMOTE).hasAttribute("disabled"), false);

  // The reload behind a key is still out: both buttons are enabled, on a
  // render that holds the guard from before the key. Neither request leaves.
  host.holdingSnapshots = true;
  await view.press("a");
  await view.click(view.button(QUEUE_DRAIN));
  assert.deepEqual(host.deliveries, [], "no drain on the old guard, and none without a guard");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  host.releaseSnapshots();
  await settle();
  assert.deepEqual(said(view, "alert"), [], "the reload landed");

  host.holdingSnapshots = true;
  await view.press("b");
  await view.click(view.button(QUEUE_PROMOTE));
  assert.deepEqual(host.deliveries, [], "no promote on the old guard, and none without a guard");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);

  // That reload is answered 503: both stay disabled, each with the reason.
  host.unreadable.add("t1");
  host.releaseSnapshots();
  await settle();
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));
  assert.ok(disabledAsStale(view.button(QUEUE_DRAIN)));
  assert.ok(disabledAsStale(view.button(QUEUE_PROMOTE)));
  assert.deepEqual(host.deliveries, []);

  // A refresh that lands brings both back. The drain goes out on the guard
  // the two keys left, and delivers.
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button(QUEUE_DRAIN));
  assert.deepEqual(host.deliveries, [
    { address: "t1", request: "drain", body: { expected_guard: host.guardAfter(2) }, status: 200 },
  ]);
  assert.equal(host.guard("t1"), host.guardAfter(3));

  // So does a promote, on the guard the drain left.
  host.enqueue("t1", "second queued prompt");
  await view.click(view.button(REFRESH));
  await view.click(view.button(QUEUE_PROMOTE));
  assert.deepEqual(host.deliveries[1], {
    address: "t1",
    request: "promote",
    body: { expected_guard: host.guardAfter(3) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue request that delivers at once outdates the guard like an action: no guarded chord on it once its reload fails", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "run the tests");

  // An unguarded dispatch is delivered at once and moves the screen; the
  // reload behind it is answered 503.
  host.unreadable.add("t1");
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));

  // The composer's guarded chord would carry the guard from before the
  // delivery: it is disabled, with the reason.
  await openKeysDrawer(view);
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  assert.ok(disabledAsStale(view.button("down")));
  assert.deepEqual(host.actions, []);

  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button("down"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);

  // A second delivery, its reload still on its way: the render holds the
  // guard from before it and the chord can be clicked. It is not sent, and
  // the console says why instead of doing nothing.
  await view.type(view.field(DRAFT_LABEL), "and again");
  host.holdingSnapshots = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.guard("t1"), host.guardAfter(3));
  await openKeysDrawer(view);
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "no chord on the guard from before the delivery");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  // The reload lands: the alert goes and the chord is sent on the new guard.
  host.releaseSnapshots();
  await settle();
  assert.deepEqual(said(view, "alert"), []);
  await view.click(view.button("down"));
  assert.deepEqual(host.actions[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(3) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a poll that fails with no action answered since the screen was read withholds nothing", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // The screen cannot be read for a while. Nobody acted on it from here, so
  // the guard held is still the newest one this console can know.
  host.unreadable.add("t1");
  await view.click(view.button(REFRESH));
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));
  assert.deepEqual(said(view, "alert"), [], "no stale-guard alert");
  assert.doesNotMatch(view.container.textContent, STALE_KEYBOARD_HINT);
  assert.equal(boundGuard(view), host.guardAfter(0));
  assert.equal(view.button("down").hasAttribute("disabled"), false);

  // A guarded chord goes out on it, and the server takes it.
  await view.click(view.button("down"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(0) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a queue dispatch sent right after coming back to a terminal waits for its screen: the screen of the selection before binds nothing", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "run the tests");

  // t1 -> t2 -> t1 with every screen still on its way: the render has no
  // screen for t1, though one was fetched in the selection that ended.
  host.holdingSnapshots = true;
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.doesNotMatch(view.container.textContent, /guard 0x/, "no screen is on show");
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(host.deliveries, [], "nothing is delivered to a terminal whose screen is not known");
  assert.deepEqual(said(view, "alert"), ["终端快照尚未就绪关闭"]);

  // Its screen lands, and the same dispatch goes out.
  host.releaseSnapshots();
  await settle();
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  await view.unmount();
});

test("a screen answered late, after its terminal was left and selected again, lands nowhere: nothing guarded leaves on its guard", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(QUEUE_EXPECTED_GUARD));
  await view.type(view.field(DRAFT_LABEL), "first prompt");

  // A guarded dispatch is delivered at once: guard 0 -> 1. The reload behind
  // it reads the screen the delivery left, and its answer is late.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.equal(host.heldSnapshots, 1, "the reload behind the dispatch, holding guard 1");

  // t1 -> t2 -> t1. Meanwhile somebody else acts on t1: guard 1 -> 2. The
  // first screen of the new selection reads guard 2, and is on its way too.
  await view.click(view.terminal("t2"));
  host.actElsewhere("t1");
  await view.click(view.terminal("t1"));
  assert.equal(host.guard("t1"), host.guardAfter(2));
  assert.equal(host.heldSnapshots, 2, "the late reload, and this selection's first screen");
  await view.type(view.field(DRAFT_LABEL), "second prompt");

  // The late answer arrives first, with t1 selected: same address, another
  // selection. Its screen is not shown and its guard binds nothing.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.heldSnapshots, 1, "this selection's screen is still out");
  assert.doesNotMatch(view.container.textContent, /guard 0x/, "no screen is on show");
  assert.ok(!view.container.textContent.includes(host.guardAfter(1)), "the late guard is nowhere on the page");
  assert.notEqual(boundGuard(view), host.guardAfter(1), "nor bound to the workbench");
  // Ctrl+Enter in the draft is the dispatch, whatever its button says.
  fire(view.field(DRAFT_LABEL), "keydown", { key: "Enter", ctrlKey: true });
  await settle();
  assert.equal(host.deliveries.length, 1, "no dispatch leaves on the late guard");
  await openKeysDrawer(view);
  assert.equal(view.button("down").hasAttribute("disabled"), true, "nor can a guarded chord be clicked");
  assert.deepEqual(host.actions, []);
  assert.equal(host.conflicts(), 0);

  // The screen of this selection lands: guard 2 is on show, a guarded chord
  // goes out on it, and the dispatch on the guard the chord left.
  host.releaseSnapshots();
  await settle();
  assert.match(view.container.textContent, new RegExp(`guard ${host.guardAfter(2)}`));
  await view.click(view.button("down"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(2) },
      status: 200,
    },
  ]);
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].body.text, "second prompt");
  assert.equal(host.deliveries[1].body.expected_guard, host.guardAfter(3));
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(host.conflicts(), 0, "no request ever carried a guard the terminal had left");
  await view.unmount();
});

test("a failed reload answered late, after its terminal was left and selected again, says nothing in the new selection", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "first prompt");

  // A dispatch is delivered at once. The reload behind it finds the screen
  // unreadable, and its 503 is late; the screen reads again right after.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  host.unreadable.add("t1");
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.timeline.filter((entry) => entry === "snapshot of t1 -> 503").length, 1);
  host.unreadable.delete("t1");

  // t1 -> t2 -> t1: the new selection waits for its own first screen.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.equal(host.heldSnapshots, 2, "the late 503, and this selection's first screen");
  assert.match(view.container.textContent, /加载中…/);

  // The late 503 arrives first. The new selection is still loading, as it
  // was: no failure of a reload it never asked for, and no alert.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.timeline.filter((entry) => entry === "reload of t1 released").length, 1, "the 503 was answered");
  assert.match(view.container.textContent, /加载中…/, "still loading");
  assert.doesNotMatch(view.container.textContent, /terminal host unavailable/, "the late failure is not on show");
  assert.deepEqual(said(view, "alert"), []);

  // Its own screen lands and is shown, and a guarded chord goes out on it.
  host.releaseSnapshots();
  await settle();
  assert.match(view.container.textContent, new RegExp(`guard ${host.guardAfter(1)}`));
  assert.doesNotMatch(view.container.textContent, /加载中…|terminal host unavailable/);
  assert.deepEqual(said(view, "alert"), []);
  await openKeysDrawer(view);
  await view.click(view.button("down"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a poll answered after a later reload has landed does not put its older screen and guard back", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);

  // A poll reads the screen at guard 0, and its answer is late.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  await view.click(view.button(REFRESH));
  assert.equal(host.heldSnapshots, 1, "the poll, holding guard 0");

  // A chord moves the guard to 1. Its reload starts after the poll and reads
  // guard 1; it is answered first, and that is the screen on show.
  await view.click(view.button("down"));
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.equal(host.heldSnapshots, 2, "the poll, and the chord's reload");
  host.releaseSnapshot("t1", "newest");
  await settle();
  assert.match(view.container.textContent, new RegExp(`guard ${host.guardAfter(1)}`));

  // The poll's answer arrives now, in the same selection: an older screen.
  // It replaces nothing, and withholds nothing.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.heldSnapshots, 0);
  assert.match(view.container.textContent, new RegExp(`guard ${host.guardAfter(1)}`), "guard 1 is still on show");
  assert.equal(boundGuard(view), host.guardAfter(1));
  assert.deepEqual(said(view, "alert"), []);

  // The next chord goes out on guard 1, and the terminal takes it.
  host.releaseSnapshots();
  await view.click(view.button("down"));
  assert.deepEqual(
    host.actions.map((sent) => [guardOfAction(sent.action), sent.status]),
    [
      [host.guardAfter(0), 200],
      [host.guardAfter(1), 200],
    ],
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("an action or a queue dispatch answered after its terminal was left and selected again reports nothing in the new selection", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);

  // A chord is taken (guard 0 -> 1) and its answer is late: t1 -> t2 -> t1
  // meanwhile. The new selection reads the screen the chord left.
  host.holdingActions = true;
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.match(view.container.textContent, new RegExp(`guard ${host.guardAfter(1)}`));

  // The answer arrives with t1 selected again. It is the result of a click
  // made in a selection that has ended: it is not reported here, the composer
  // is free, and the next chord goes out on the guard the first one left.
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's chord");
  assert.deepEqual(said(view, "alert"), []);
  // The terminal round trip collapsed the drawer (override clears on switch);
  // reopen it so this selection's own chord can be clicked.
  await openKeysDrawer(view);
  await view.click(view.button("down"));
  assert.deepEqual(
    host.actions.map((sent) => [guardOfAction(sent.action), sent.status]),
    [
      [host.guardAfter(0), 200],
      [host.guardAfter(1), 200],
    ],
  );
  assert.deepEqual(said(view, "status"), ["已发送按键 · 第 2 轮 · 空闲"], "this selection's own chord is reported");

  // The same for a queue dispatch that is delivered at once (guard 2 -> 3).
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.deepEqual(said(view, "status"), [], "a new selection starts with nothing to report");
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's dispatch");
  assert.deepEqual(said(view, "alert"), []);

  // The delivery it tells of is later than the screen this selection read:
  // that screen is reloaded, and a guarded chord goes out on guard 3.
  await openKeysDrawer(view);
  await view.click(view.button("down"));
  assert.deepEqual(host.actions[2], {
    address: "t1",
    action: { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(3) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue list answered late, after its terminal was left and selected again, is not the new selection's queue", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.enqueue("t1", "prompt-alpha");
  const view = await mountConsole(host, "t1");
  const shows = (text: string) => view.container.textContent.includes(text);
  assert.ok(shows("prompt-alpha"));

  // A dispatch is answered; the queue reload behind it reads the queue as it
  // is then, one item waiting, and its answer is late.
  await view.type(view.field(DRAFT_LABEL), "delivered at once");
  host.holdingQueueLists = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.heldQueueLists, 1, "the reload behind the dispatch");

  // t1 -> t2 -> t1, and a second item is queued meanwhile. The new
  // selection's own read of the queue holds both, and is on its way too.
  await view.click(view.terminal("t2"));
  host.enqueue("t1", "prompt-beta");
  await view.click(view.terminal("t1"));
  assert.equal(host.heldQueueLists, 2, "the late reload, and this selection's first read");
  assert.ok(!shows("prompt-alpha"), "the new selection has no queue yet");

  // The late list arrives first: it is the queue of a selection that ended.
  host.releaseQueueLists("t1", "oldest");
  await settle();
  assert.equal(host.heldQueueLists, 1);
  assert.ok(!shows("prompt-alpha"), "the late list is not shown as this selection's queue");

  host.releaseQueueLists();
  await settle();
  assert.ok(shows("prompt-alpha") && shows("prompt-beta"), "its own read is: both items");
  await view.unmount();
});

test("the composer takes one action at a time while its answer is held: two clicks are one send (R2)", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await chooseDirectIntent(view);
  await view.type(view.field(DRAFT_LABEL), "run the tests");

  // Hold the action ANSWER (not a reload): the send has reached the host and
  // the composer is in its submitting window. The R2 click-time pin binds to
  // the unchanged G0 screen and the POST is the one send.
  host.holdingActions = true;
  await view.click(sendButton(view));
  assert.equal(host.actions.length, 1, "the send reached the host once");
  assert.equal(host.actions[0].action.action, "send_text");
  assert.equal(host.actions[0].status, 200);
  assert.equal(
    (host.actions[0].action as TuiAction & { policy: { kind: string } }).policy.kind,
    "only_if",
  );

  // A second click on the send and a chord while the first answer is held:
  // both controls are disabled; the raw clicks must not queue another action.
  const sending = sendButton(view);
  const downPill = view.button("down");
  assert.equal(sending.hasAttribute("disabled"), true, "the send is disabled meanwhile");
  assert.equal(downPill.hasAttribute("disabled"), true, "down is disabled meanwhile");
  fire(sending, "click", { button: 0 });
  fire(downPill, "click", { button: 0 });
  await settle();
  assert.equal(host.actions.length, 1, "the raw clicks added no second action");

  host.releaseActions();
  await settle();
  await settle();
  assert.deepEqual(
    host.actions.map((sent) => [sent.action.action, sent.status]),
    [["send_text", 200]],
    "the draft was submitted once, and nothing else was sent",
  );
  assert.equal(
    sendButton(view).textContent.trim(),
    "发送",
    "the submitting label cleared once the answer landed",
  );
  assert.equal(
    view.button("down").hasAttribute("disabled"),
    false,
    "the guarded chord pill is live again (the empty draft only disables the text send)",
  );
  assert.equal(view.field(DRAFT_LABEL).value, "", "the sent draft was released");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("keys typed ahead go with the terminal screen when it leaves the document under a mounted console", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // A key is out and unanswered; Ctrl+C is typed ahead behind it.
  host.holdingActions = true;
  await view.press("a");
  await view.press("c", { ctrlKey: true });
  assert.equal(host.actions.length, 1);

  // A poll finds the terminal gone: the screen gives way to the notice. The
  // console, its selection and Direct Keyboard all stay as they were.
  const viewport = view.viewport();
  host.gone.add("t1");
  await view.click(view.button(REFRESH));
  assert.equal(viewport.isConnected, false, "the terminal screen left the document");
  assert.match(view.container.textContent, /终端 t1 已不存在或已释放/);

  // The terminal is back by the time the key is answered and its reload lands.
  host.gone.delete("t1");
  host.releaseActions();
  await settle();
  assert.equal(view.viewport().isConnected, true, "the screen is shown again");
  assert.deepEqual(interrupts(host), [], "what was typed into the screen that left is not sent");
  assert.equal(host.actions.length, 1);

  // Direct Keyboard still works on the screen that came back.
  await view.press("b");
  assert.deepEqual(host.actions[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["b"], expected_guard: host.guardAfter(1) },
    status: 200,
  });
  await view.unmount();
});

test("keys typed ahead survive the console re-rendering and leave as one batch on the reloaded guard", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  host.holdingSnapshots = true;
  await view.press("a");
  await view.press("b");
  // The console renders again while the keys wait (a draft is typed, the
  // list is filtered): the terminal screen stays in the document throughout.
  await view.type(view.field(DRAFT_LABEL), "a draft");
  await view.press("Enter");
  await view.type(view.field("筛选发现的全局终端"), "t1");
  assert.equal(host.actions.length, 1, "b and Enter wait behind a's reload");

  host.releaseSnapshots();
  await settle();
  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [
      { action: "send_keys", keys: ["a"], expected_guard: host.guardAfter(0) },
      { action: "send_keys", keys: ["b", "enter"], expected_guard: host.guardAfter(1) },
    ],
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a guarded composer chord clicked during a Direct Keyboard key's reload carries the reloaded guard", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  await view.click(view.button(DIRECT_KEYBOARD_OFF));

  // ArrowUp moves the terminal's guard; its reload is held, so the composer
  // still shows the guard from before.
  host.holdingSnapshots = true;
  await view.press("ArrowUp");
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.equal(host.heldSnapshots, 1);
  assert.equal(boundGuard(view), host.guardAfter(0));

  // The composer's Down chord is clicked meanwhile and waits its turn.
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1, "the chord waits behind the reload");

  host.releaseSnapshots();
  await settle();

  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [
      { action: "send_keys", keys: ["up"], expected_guard: host.guardAfter(0) },
      { action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(1) },
    ],
    "the chord is bound to the guard the reload brought",
  );
  assert.equal(host.conflicts(), 0, "no 409");
  assert.equal(host.guard("t1"), host.guardAfter(2), "both keys landed");
  await view.unmount();
});

test("a sent text clears its own draft at once and never a draft typed during the reload", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await chooseDirectIntent(view);
  const draft = view.field(DRAFT_LABEL);

  await view.type(draft, "first prompt");
  host.holdingSnapshots = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_text");
  assert.equal(host.actions[0].status, 200);
  assert.equal(host.heldSnapshots, 1, "the reload behind the send is held");
  assert.equal(draft.value, "", "the sent draft is cleared when the terminal took it, before the reload");

  await view.type(draft, "new unsent draft");
  host.releaseSnapshots();
  await settle();
  assert.equal(draft.value, "new unsent draft", "the reload leaves the new draft alone");
  assert.equal(host.actions.length, 1, "and the new draft was not sent");
  await view.unmount();
});

test("R2: a direct text queued behind a held reload that moves the guard is pinned to the click screen and refused; the edited draft stays", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await chooseDirectIntent(view);
  const draft = view.field(DRAFT_LABEL);

  await view.type(draft, "first prompt");
  // The earlier Direct Keyboard key's action moves the turn/guard; its reload
  // is held, so the screen on show (and the click-time pin) is still G0.
  await view.click(view.button(DIRECT_KEYBOARD_OFF));
  host.holdingSnapshots = true;
  await view.press("a");
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.actions.length, 1, "the text waits behind the key's reload");
  await view.type(draft, "first prompt, and more");

  // The held reload lands the post-`a` screen with guard G1. The queued text
  // link binds then: the click-time pin G0 no longer matches -> clean refusal,
  // NO send_text POST, and the draft edited after the click is preserved.
  host.releaseSnapshots();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "the pinned text is refused, never sent against G1");
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.actions[0].status, 200);
  assert.equal(host.conflicts(), 0);
  assert.match(
    said(view, "alert").join("\n"),
    /点击发送时的屏幕版本已变化，文本未发送/,
    "the operator sees the changed-screen failure banner",
  );
  assert.equal(draft.value, "first prompt, and more", "what was typed after the click is kept");

  // Re-sending the preserved draft on the now-current G1 screen works: the new
  // click captures G1 and the pin matches.
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.actions.length, 2);
  assert.equal(host.actions[1].action.action, "send_text");
  assert.equal(host.actions[1].status, 200);
  assert.equal(
    (host.actions[1].action as TuiAction & { policy: { expected_guard?: string } }).policy
      .expected_guard,
    host.guardAfter(1),
  );
  assert.equal(draft.value, "", "the re-sent draft is released");
  await view.unmount();
});

test("sent custom chords clear their own input at once and never chords typed during the reload", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);
  const chords = view.field(CHORD_DRAFT);

  await view.type(chords, "down enter");
  host.holdingSnapshots = true;
  await view.click(view.button(SEND_CHORDS));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["down", "enter"], expected_guard: host.guardAfter(0) },
      status: 200,
    },
  ]);
  assert.equal(chords.value, "", "the sent chords are cleared when the terminal took them");

  await view.type(chords, "up");
  host.releaseSnapshots();
  await settle();
  assert.equal(chords.value, "up", "the reload leaves the new chords alone");
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

// ---------------------------------------------------------------------------
// Review R7: a spent idempotency key, and an answer that clears a newer draft
// ---------------------------------------------------------------------------

const QUEUE_EDIT = "编辑";
const QUEUE_SAVE = "保存";
/** The idempotency key the workbench holds for its next dispatch. The view
 * makes every key itself and names it as a data attribute; no field shows it. */
const heldKey = (view: MountedConsole): string =>
  view.container
    .find("the workbench's held key", (element) => element.hasAttribute("data-queue-key"))
    .getAttribute("data-queue-key") ?? "";
/** The keys the queue dispatches reached the host with, in arrival order. */
const dispatchKeys = (host: TerminalHost) => host.deliveries.map((sent) => sent.body.key);

test("a queue dispatch answered after its terminal was left and selected again has spent its key: the next draft leaves under a fresh one", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  // Draft #1 is dispatched under K1 and delivered; its answer is late.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.equal(typeof k1, "string");
  assert.equal(heldKey(view), k1, "the composer holds the key it sent");

  // t1 -> t2 -> t1, then the answer: it is the earlier selection's, and says
  // nothing here. The key it answers for is spent all the same.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's dispatch");
  assert.deepEqual(said(view, "alert"), []);
  assert.equal(view.field(DRAFT_LABEL).value, "first prompt", "the draft on show is not the late answer's to clear");
  assert.notEqual(heldKey(view), k1, "the spent key is no longer held");

  // Draft #2, a different one, is its own request: a key of its own, taken.
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.body.text, sent.status]),
    [
      ["first prompt", 200],
      ["second prompt", 200],
    ],
  );
  const [, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1, "draft #2 does not leave under draft #1's key");
  assert.equal(host.conflicts(), 0, "no 409");
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#2 已送达关闭"]);
  assert.equal(view.field(DRAFT_LABEL).value, "", "its own answer clears its own draft");
  assert.ok(![k1, k2].includes(heldKey(view)), "and its key is spent in turn");
  await view.unmount();
});

test("a different draft dispatched before the earlier dispatch is answered does not leave under its key either", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));

  // No answer for K1 yet: whether the server kept it is not known here. It
  // was sent as draft #1, so draft #2 gets a key of its own as it leaves.
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 2);
  const [, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1);
  assert.deepEqual(host.deliveries[1].body.text, "second prompt");
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(heldKey(view), k2, "the composer shows the key that left");

  // Both answers land, the late one first: one result, of this selection's
  // dispatch, and neither key is held any more.
  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0, "no 409");
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#2 已送达关闭"]);
  assert.equal(view.field(DRAFT_LABEL).value, "");
  assert.ok(![k1, k2].includes(heldKey(view)));
  await view.unmount();
});

test("a dispatch sent again unchanged before its answer is the same request under the same key: a replay, one delivery", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));

  // The draft is as it was sent and nothing says it arrived: sending it again
  // is the retry an idempotency key is for.
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1]);
  assert.deepEqual(
    host.timeline.filter((entry) => entry.startsWith("POST t1 queue")),
    ["POST t1 queue dispatch -> 200", "POST t1 queue dispatch -> 200 replayed"],
  );
  assert.equal(host.guard("t1"), host.guardAfter(1), "delivered once");

  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#1 已送达 · 重复提交已合并关闭"]);
  assert.notEqual(heldKey(view), k1, "answered, the key is spent");
  await view.unmount();
});

test("the same words dispatched to another terminal are another request: a key of their own, no 409", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  await view.click(view.terminal("t2"));
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "the draft goes along to the next terminal");
  await view.click(view.button(SEND_BUTTON));

  const [k1, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1);
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.address, sent.status]),
    [
      ["t1", 200],
      ["t2", 200],
    ],
  );
  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(said(view, "alert"), []);
  await view.unmount();
});

// ---------------------------------------------------------------------------
// Review R8, Wave 3: the operator no longer types a key. Every key is the
// view's own, and a key the server refuses is never swapped behind its back.
// ---------------------------------------------------------------------------

const QUEUE_NEW_KEY = "换个编号";

test("the operator never types a key: no key field, and the same prompt asked for again is a new request under a fresh key", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  assert.deepEqual(
    view.container.findAll((element) => element.nodeName === "INPUT" && /key/i.test(element.getAttribute("aria-label") ?? "")),
    [],
    "no idempotency key field",
  );

  // Draft #1 leaves under a key of the view's own, and is taken.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.match(k1 ?? "", /^webq-/);
  assert.deepEqual(said(view, "status"), ["#1 已送达关闭"]);
  assert.notEqual(heldKey(view), k1, "taken, the key is no longer held");

  // The same words sent again are the operator asking again: a request of
  // its own, under a fresh key, delivered again.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  await view.click(view.button(SEND_BUTTON));
  const [, k2] = dispatchKeys(host);
  assert.match(k2 ?? "", /^webq-/);
  assert.notEqual(k2, k1, "a taken key is never sent again");
  assert.deepEqual(
    host.timeline.filter((entry) => entry.startsWith("POST t1 queue")),
    ["POST t1 queue dispatch -> 200", "POST t1 queue dispatch -> 200"],
  );
  assert.equal(host.guard("t1"), host.guardAfter(2), "delivered twice, as asked");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a key the server refuses is the server's 409 to say: no other key is sent in its place, and a new one is the operator's call", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");

  // The server already holds the key the draft leaves with, for another
  // request: the dispatch is refused, and nothing else is sent.
  host.keyTakenElsewhere = true;
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.body.key, sent.body.text, sent.status]),
    [[k1, "second prompt", 409]],
  );
  assert.equal(host.guard("t1"), host.guardAfter(0), "nothing delivered");
  const [refusal, ...others] = said(view, "alert");
  assert.match(refusal, /投递编号已被另一条占用，未发送，也不会自动重试/);
  assert.deepEqual(others, []);
  assert.equal(heldKey(view), k1, "the refused key stays until the operator replaces it");
  assert.equal(view.field(DRAFT_LABEL).value, "second prompt", "and the draft with it");

  // Sent again without a new key: the same request, the same refusal.
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1], "no other key is put in its place");

  // A new key, asked for: a key of the view's own, and the draft is delivered.
  await view.click(view.button(QUEUE_NEW_KEY));
  assert.deepEqual(said(view, "alert"), []);
  const k2 = heldKey(view);
  assert.notEqual(k2, k1);
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1, k2]);
  assert.equal(host.deliveries[2].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  await view.unmount();
});

test("a text sent, its terminal left and selected again, and the same text typed again: the late answer leaves the new draft alone", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await chooseDirectIntent(view);

  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.actions.length, 1);
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "not cleared before the terminal's answer");

  // t1 -> t2 -> t1, and the operator types the same words again: a new draft.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  await view.type(view.field(DRAFT_LABEL), "same prompt");

  host.releaseActions();
  await settle();
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "the earlier send's answer does not clear it");
  assert.deepEqual(said(view, "status"), []);
  assert.equal(host.actions.length, 1, "and nothing more was sent");

  // Sent from this selection, it is cleared by its own answer.
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.actions.length, 2);
  assert.equal(host.actions[1].status, 200);
  assert.equal(view.field(DRAFT_LABEL).value, "");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a draft left as it was is not cleared by an answer that lands in a later selection", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await chooseDirectIntent(view);
  await openKeysDrawer(view);

  // Text and chords, each sent and answered late, after t1 -> t2 -> t1.
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  host.releaseActions();
  await settle();
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "what an action consumed is released in its own selection only");
  assert.deepEqual(said(view, "status"), []);

  // The t1 -> t2 -> t1 round trip collapsed the drawer; reopen it to type the
  // chord draft in this selection.
  await openKeysDrawer(view);
  await view.type(view.field(CHORD_DRAFT), "down enter");
  host.holdingActions = true;
  await view.click(view.button(SEND_CHORDS));
  assert.equal(host.actions.length, 2);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  host.releaseActions();
  await settle();
  // The round trip collapsed the drawer again; the lifted chord draft survived
  // because its release is epoch-guarded (the click's selection ended).
  await openKeysDrawer(view);
  assert.equal(view.field(CHORD_DRAFT).value, "down enter");
  assert.deepEqual(said(view, "status"), []);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("the same words typed again while their send is in flight are a new draft: the answer clears nothing", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");

  // A queue dispatch.
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), ["#1 已送达关闭"], "the dispatch is answered and reported");
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "and the draft typed since stays");

  // A sent text: the unified composer carries one draft for every path.
  await chooseDirectIntent(view);
  await openKeysDrawer(view);
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.actions.length, 1);
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.releaseActions();
  await settle();
  assert.equal(host.actions[0].status, 200);
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt");

  // Custom chords.
  await view.type(view.field(CHORD_DRAFT), "down");
  host.holdingActions = true;
  await view.click(view.button(SEND_CHORDS));
  assert.equal(host.actions.length, 2);
  await view.type(view.field(CHORD_DRAFT), "down");
  host.releaseActions();
  await settle();
  assert.equal(host.actions[1].status, 200);
  assert.equal(view.field(CHORD_DRAFT).value, "down");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue item's editor closes on the text it saved, and stays open on one typed while the save was out", async () => {
  const host = terminalHost(["t1"]);
  host.enqueue("t1", "queued prompt");
  const view = await mountConsole(host, "t1");
  const EDITOR = "编辑队列项 #1";
  const editors = () => view.container.findAll((element) => element.getAttribute("aria-label") === EDITOR);

  // Saved and answered with nothing typed since: the editor closes.
  await view.click(view.button(QUEUE_EDIT));
  await view.type(view.field(EDITOR), "edited prompt");
  await view.click(view.button(QUEUE_SAVE));
  assert.deepEqual(host.timeline.filter((entry) => entry.startsWith("PATCH")), ["PATCH t1 queue item 1"]);
  assert.equal(editors().length, 0, "closed on the text it saved");
  assert.ok(view.container.textContent.includes("edited prompt"));

  // Saved, and more is typed before the answer: that is not the saved text.
  await view.click(view.button(QUEUE_EDIT));
  await view.type(view.field(EDITOR), "edited again");
  host.holdingActions = true;
  await view.click(view.button(QUEUE_SAVE));
  await view.type(view.field(EDITOR), "edited again, and more");
  host.releaseActions();
  await settle();
  assert.equal(editors().length, 1, "the editor stays open");
  assert.equal(view.field(EDITOR).value, "edited again, and more");
  assert.deepEqual(said(view, "status"), ["已保存队列项 #1关闭"], "the save itself is reported");
  await view.unmount();
});

// ---------------------------------------------------------------------------
// The list on a control plane with no terminals of its own
// ---------------------------------------------------------------------------

/** One agent of `/api/fleet` with the status the server derived. */
function fleetAgent(session: string, status: AgentStatus): FleetAgent {
  return {
    label: null,
    task_title: null,
    mission_name: null,
    session_id: session,
    agent_id: session.replace(/^session_/, "agent_"),
    role: session === "session_supervisor" ? "supervisor" : "worker",
    role_rank: session === "session_supervisor" ? 0 : 1,
    engine: "claude",
    live: status.kind !== "ended",
    execution_id: `exec_${session.length}`,
    started_at_ms: Date.now() - 3_600_000,
    ended_at_ms: status.kind === "ended" ? status.at_ms : null,
    // The judge's opinion, which the page of 2026-11-30 showed as
    // "等待输入": the list never reads it.
    state: "WAITING",
    state_since_ms: null,
    attention: true,
    judged_at_ms: null,
    task: null,
    judgement: null,
    status,
    delivered_task: null,
    activity: {
      current_tool: null,
      current_tool_summary: null,
      jobs: [],
      last_event_name: null,
      last_event_at_ms: null,
      turn_open: null,
      turn_at_ms: null,
      event_count: null,
      tool_calls: null,
      executions: null,
    },
  };
}

test("a control plane with no terminals of its own lists every agent of the log, the exited ones under 含已退出", async () => {
  const ago = (ms: number) => Date.now() - ms;
  const fleet = [
    fleetAgent("session_supervisor", { kind: "idle", since_ms: ago(98 * 60_000) }),
    fleetAgent("session_resident_flake", { kind: "idle", since_ms: ago(95 * 60_000) }),
    fleetAgent("session_resident_rsi", { kind: "unreachable", since_ms: ago(3_600_000) }),
    fleetAgent("session_worker_tests_599", { kind: "working", since_ms: ago(60_000) }),
    fleetAgent("session_worker_docs_590", { kind: "ended", at_ms: ago(86_400_000), end: { how: "stopped" } }),
    fleetAgent("session_worker_old_12", { kind: "ended", at_ms: null, end: { how: "never_started" } }),
  ];
  // GCP's `/api/agents`: no terminal on this host, with or without `?all=true`.
  const host = terminalHost([]);
  const opened: string[] = [];
  const view = await mountConsole(host, null, {
    fleet: { agents: fleet, error: null, checkedAt: Date.now() },
    onOpenAgent: (session) => opened.push(session),
  });
  const rows = () =>
    view.container
      .find("the agents list", (element) => element.nodeName === "SECTION" && element.getAttribute("aria-label") === "智能体")
      .findAll((element) => element.nodeName === "BUTTON" && element.parentNode?.nodeName === "LI");
  const listed = () =>
    rows().map(
      (row) =>
        row
          .find("the agent's id", (element) => element.getAttribute("title")?.startsWith("agent_") === true)
          .getAttribute("title"),
    );

  assert.deepEqual(listed(), [
    "agent_supervisor",
    "agent_resident_flake",
    "agent_resident_rsi",
    "agent_worker_tests_599",
  ]);
  // Each in the server's words, none of them "waiting" on the judge's
  // word: one of four labels, its reason and its next action on the row.
  const words = rows().map((row) => row.textContent);
  assert.match(words[0], /空闲它这一轮已结束，没有待办给它安排工作/);
  assert.match(words[2], /离线近 2 分钟没有 Bridge 确认它的引擎在运行.*检查工厂循环/);
  assert.match(words[3], /工作中.*看它在做什么/);
  assert.ok(words.every((text) => !/等待/.test(text)), words.join(" | "));
  assert.ok(words.every((text) => !/没有它的终端/.test(text)), "no row repeats the host's terminals");
  assert.match(view.container.textContent, /另有 2 个已退出的智能体/);
  assert.match(view.container.textContent, /这台主机上没有终端/);

  await view.click(view.button("含已退出"));
  assert.deepEqual(listed(), fleet.map((agent) => agent.agent_id));
  assert.match(rows()[4].textContent, /离线它被停止了查看它做过什么/);
  assert.match(rows()[5].textContent, /离线它从未启动查看它做过什么/);
  const labels = new Set(rows().map((row) => /^(supervisor|resident flake|resident rsi|worker tests 599|worker docs 590|worker old 12)(工作中|空闲|等你处理|离线)/.exec(row.textContent)?.[1]));
  assert.ok(!labels.has(undefined), [...labels].join(", "));
  assert.doesNotMatch(view.container.textContent, /另有 \d+ 个已退出的智能体/);

  // An agent with no terminal here opens its Fleet page.
  await view.click(rows()[0]);
  assert.deepEqual(opened, ["session_supervisor"]);
  await view.unmount();
});

test("a failed discovery reads as a failure with its reason and age, never as a host with no terminals", async () => {
  // PR #353 review: a discovery answered 503 rendered "No terminals on this host".
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const host = terminalHost([]);
  host.discoveryFails = 503;
  const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  const text = view.container.textContent;
  assert.match(text, /这台主机的终端服务没有响应 · 还没有读到过/);
  assert.doesNotMatch(text, /没有终端|没有它的终端/, "no empty host, on no row either");
  assert.match(text, /打开左侧智能体的详情/, "the pane points to the agents' details");
  assert.doesNotMatch(text, /connection refused/, "never the server's words");
  await view.unmount();
});

test("a failed fleet read says so and how old the list is, never 'reading' forever", async () => {
  const host = terminalHost([]);
  const never = await mountConsole(host, null, {
    fleet: { agents: null, error: "HTTP 500: relation spawn_x does not exist", checkedAt: null },
  });
  assert.match(never.container.textContent, /读不到服务器上的智能体记录 · 还没有读到过/);
  assert.doesNotMatch(never.container.textContent, /正在读取智能体/);
  assert.doesNotMatch(never.container.textContent, /relation spawn_x/);
  await never.unmount();

  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const stale = await mountConsole(terminalHost([]), null, {
    fleet: { agents: fleet, error: "HTTP 502", checkedAt: Date.now() - 5 * 60_000 },
  });
  assert.match(stale.container.textContent, /读不到服务器上的智能体记录 · 下面是 .+ 读到的/);
  assert.match(stale.container.textContent, /supervisor/, "the last list stays, marked old");
  await stale.unmount();
});

test("with 含已退出 on, a session's earlier terminal is listed beside the one its row opens", async () => {
  // PR #353 review: an exited terminal and its live successor of one
  // session; both addresses were dropped from the terminal list.
  const fleet = [fleetAgent("session_worker_docs_590", { kind: "working", since_ms: Date.now() - 60_000 })];
  const host = terminalHost([]);
  const owned = (address: string, live: boolean) => ({
    ...discoveredTerminal(address),
    origin: { kind: "spawn_managed", owner_session: "session_worker_docs_590", terminal_name: `spawn-${address}`, workspace: "/repo" },
    state: live ? { state: "live", pid: 4242 } : { state: "exited", cause: { kind: "code", code: 0 } },
  });
  host.listed = [owned("earlier-t1", false), owned("current-t9", true)];
  const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  await view.click(view.button("含已退出"));
  const terminals = view.container.find(
    "the terminal list",
    (element) => element.nodeName === "UL" && /earlier-t1/.test(element.textContent),
  );
  assert.match(terminals.textContent, /earlier-t1/);
  assert.doesNotMatch(terminals.textContent, /current-t9/, "the live one is the row's");
  await view.unmount();
});

test("a refused discovery (401, 403) reads as a failure in plain words, never the server's", async () => {
  // PR #353 review round 2: a rendered 403 showed the server's raw text.
  for (const status of [401, 403]) {
    const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
    const host = terminalHost([]);
    host.discoveryFails = status;
    const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
    const text = view.container.textContent;
    assert.match(text, /无权查看这台主机的终端 · 还没有读到过/, `${status}`);
    assert.doesNotMatch(text, /herdr-core|connection refused|unauthorized|forbidden/i, `${status}: never the server's words`);
    assert.doesNotMatch(text, /没有终端|没有它的终端/, `${status}: no empty host`);
    await view.unmount();
  }
});

test("the Agents header counts nothing: no badge mixing the log's agents with this host's terminals", async () => {
  // PR #353 review round 2: one number of two different lists.
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const view = await mountConsole(terminalHost(["t1", "t2"]), null, {
    fleet: { agents: fleet, error: null, checkedAt: Date.now() },
  });
  const header = view.container.find("the page title", (element) => element.nodeName === "H1");
  assert.equal(header.textContent, "Agents");
  assert.doesNotMatch(header.parentNode?.textContent ?? "", /\d/, "no count beside the title");
  await view.unmount();
});

test("an empty host says so once; the pane points to the agents' details and their input", async () => {
  // PR #353 round 3 review: "No terminals on this host" twice, and a hint
  // that input needs the worker's host.
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const view = await mountConsole(terminalHost([]), null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  const text = view.container.textContent;
  assert.equal(text.split("这台主机上没有终端").length - 1, 1, text);
  assert.match(text, /打开左侧智能体的详情/);
  assert.match(text, /在它的详情里可以给它发消息/);
  assert.doesNotMatch(text, /输入只在|input .*only/);
  await view.unmount();
});

test("a refused read again after a successful one says when the list was last read, and hides it", async () => {
  // PR #353 round 3 review: a 403 after a read said "never read yet".
  for (const status of [401, 403]) {
    const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
    const host = terminalHost(["t1"]);
    const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
    const rowsOfT1 = () =>
      view.container.findAll((element) => element.nodeName === "LI" && /t1/.test(element.textContent)).length;
    assert.ok(rowsOfT1() > 0, `${status}: read`);
    host.discoveryFails = status;
    await view.click(view.button(REFRESH));
    const text = view.container.textContent;
    assert.match(text, /无权查看这台主机的终端 · 上次读到是/, `${status}: ${text}`);
    assert.doesNotMatch(text, /还没有读到过/, `${status}`);
    assert.equal(rowsOfT1(), 0, `${status}: the refused list is hidden`);
    await view.unmount();
  }
});

// ---------------------------------------------------------------------------
// R2 (Codex round 1 on PR #454): choice chord resolution + click-time guard
// pin, the restored default policy table, the queue-intent screen-check lock,
// IME / key-repeat / disabled-Enter hardening, and the small P2s (floor-down
// font fit, roving radios, KeysDrawer manual-override lifecycle).
// ---------------------------------------------------------------------------

test("R2 pure: fitScreenFontSize rounds the half step DOWN before clamping", () => {
  // 618 / (100 * 0.6) = 10.3 -> floor half-step 10 (round-to-nearest would give 10.5).
  assert.equal(consoleHelpers.fitScreenFontSize(618, 100, 0.6), 10);
  // 627 / 60 = 10.45 -> floor half-step 10 (nearest would step to 10.5).
  assert.equal(consoleHelpers.fitScreenFontSize(627, 100, 0.6), 10);
  // Exactly 10.5 stays 10.5.
  assert.equal(consoleHelpers.fitScreenFontSize(630, 100, 0.6), 10.5);
  // Default 0.6 ratio: 720 / (120 * 0.6) = 10.
  assert.equal(consoleHelpers.fitScreenFontSize(720, 120), 10);
  assert.equal(consoleHelpers.fitScreenFontSize(2000, 80), 12, "clamp to the native max");
  assert.equal(consoleHelpers.fitScreenFontSize(100, 200), 9.5, "clamp to the readable floor");
  assert.equal(consoleHelpers.fitScreenFontSize(Number.NaN, 80), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(0, 80), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(100, 0), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(100, 1.5), 12, "cols must be an integer");
  assert.equal(consoleHelpers.fitScreenFontSize(100, 80, 0), 9.5, "a zero ratio falls back to 0.6; the tiny ideal then clamps to the readable floor");
});

test("R2 pure: nextRadioValue walks, wraps and skips disabled values", () => {
  const modes = ["fit", "one-to-one"] as const;
  assert.equal(consoleHelpers.nextRadioValue(modes, "fit", "ArrowRight"), "one-to-one");
  assert.equal(consoleHelpers.nextRadioValue(modes, "fit", "ArrowDown"), "one-to-one");
  assert.equal(consoleHelpers.nextRadioValue(modes, "one-to-one", "ArrowRight"), "fit", "wrap forward");
  assert.equal(consoleHelpers.nextRadioValue(modes, "one-to-one", "ArrowLeft"), "fit");
  assert.equal(consoleHelpers.nextRadioValue(modes, "fit", "ArrowUp"), "one-to-one", "wrap backward");
  assert.equal(consoleHelpers.nextRadioValue(modes, "fit", "Enter"), null);
  assert.equal(consoleHelpers.nextRadioValue(modes, "fit", "Tab"), null);
  assert.equal(consoleHelpers.nextRadioValue(modes, "not-a-value", "ArrowRight"), null);

  const intents = ["auto", "queue", "steer", "direct"] as const;
  assert.equal(
    consoleHelpers.nextRadioValue(intents, "auto", "ArrowDown", (value) => value === "queue"),
    "steer",
    "skip the disabled next value",
  );
  assert.equal(
    consoleHelpers.nextRadioValue(intents, "auto", "ArrowLeft", (value) => value === "direct"),
    "steer",
    "backward wrap skips the disabled last value",
  );
  assert.equal(
    consoleHelpers.nextRadioValue(intents, "auto", "ArrowRight", () => true),
    null,
    "every value disabled -> null",
  );
  assert.equal(consoleHelpers.nextRadioValue([], "auto", "ArrowRight"), null);
});

test("R2 rendered: the width-mode radiogroup has roving tabindex and arrow cycling with focus", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const group = radioGroup(view, "屏幕宽度模式");
  const fit = radioByValue(group, "fit");
  const oneToOne = radioByValue(group, "one-to-one");
  assert.equal(tabIndexOf(fit), 0, "the active mode is the one tab stop");
  assert.equal(tabIndexOf(oneToOne), -1);
  assert.equal(fit.getAttribute("aria-checked"), "true");
  assert.equal(oneToOne.getAttribute("aria-checked"), "false");

  fit.focus();
  const right = fire(fit, "keydown", { key: "ArrowRight" });
  assert.equal(right.defaultPrevented, true, "the radiogroup owns ArrowRight");
  await settle();
  assert.equal(oneToOne.getAttribute("aria-checked"), "true");
  assert.equal(fit.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(oneToOne), 0);
  assert.equal(tabIndexOf(fit), -1);
  assert.equal(document.activeElement, oneToOne, "focus moves to the newly selected radio");

  const left = fire(oneToOne, "keydown", { key: "ArrowLeft" });
  assert.equal(left.defaultPrevented, true);
  await settle();
  assert.equal(fit.getAttribute("aria-checked"), "true");
  assert.equal(oneToOne.getAttribute("aria-checked"), "false");
  assert.equal(document.activeElement, fit);

  const enter = fire(fit, "keydown", { key: "Enter" });
  assert.equal(enter.defaultPrevented, false, "Enter is not a radio arrow key");
  await view.unmount();
});

test("R2 rendered: the intent radiogroup cycles auto->queue->steer->direct and wraps with roving focus", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const group = radioGroup(view, "发送方式");
  const auto = radioByValue(group, "auto");
  const queue = radioByValue(group, "queue");
  const steer = radioByValue(group, "steer");
  const direct = radioByValue(group, "direct");
  assert.equal(tabIndexOf(auto), 0);
  assert.equal(tabIndexOf(queue), -1);
  assert.equal(auto.getAttribute("aria-checked"), "true");

  const down1 = fire(auto, "keydown", { key: "ArrowDown" });
  assert.equal(down1.defaultPrevented, true);
  await settle();
  assert.equal(queue.getAttribute("aria-checked"), "true");
  assert.equal(document.activeElement, queue);
  assert.equal(tabIndexOf(queue), 0);

  fire(queue, "keydown", { key: "ArrowDown" });
  await settle();
  assert.equal(steer.getAttribute("aria-checked"), "true");
  assert.equal(document.activeElement, steer);

  fire(steer, "keydown", { key: "ArrowDown" });
  await settle();
  assert.equal(direct.getAttribute("aria-checked"), "true");
  assert.equal(document.activeElement, direct);

  fire(direct, "keydown", { key: "ArrowDown" });
  await settle();
  assert.equal(auto.getAttribute("aria-checked"), "true", "ArrowDown wraps to auto");
  assert.equal(document.activeElement, auto);

  fire(auto, "keydown", { key: "ArrowUp" });
  await settle();
  assert.equal(direct.getAttribute("aria-checked"), "true", "ArrowUp wraps backward to direct");
  assert.equal(document.activeElement, direct);

  const enter = fire(direct, "keydown", { key: "Enter" });
  assert.equal(enter.defaultPrevented, false, "Enter is not a radio arrow key");
  await view.unmount();
});

test("R2 rendered: a footer-numbered choice clicks as the digit plus Enter, guarded against the click screen", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");

  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "the footer grammar makes Option 2 clickable");
  assert.equal(option2.getAttribute("data-choice-index"), "2");
  await view.click(option2);

  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "Case A: the footer range turns the clicked number into [digit, Enter] on the G0 guard",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R3 rendered: a clean line-ordered 1..=3 arrow menu walks Gamma two Down steps from the anchor", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => arrowMenuSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  const alpha = choiceButton(view, "Alpha");
  assert.equal(alpha.hasAttribute("disabled"), false, "the selected anchor is clickable (delta 0 -> Enter)");
  const gamma = choiceButton(view, "Gamma");
  assert.equal(gamma.hasAttribute("disabled"), false, "Gamma is reachable by the contiguous arrow walk");
  assert.equal(gamma.getAttribute("data-choice-index"), "3");
  await view.click(gamma);
  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["down", "down", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "Case B: Gamma is two Down steps from the selected Alpha anchor, then Enter",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R2 rendered: a choice queued behind a held reload that moves the menu guard is pinned and refused with no POST", async () => {
  const host = terminalHost(["t1"]);
  // Turn 0 (the screen on show at click time) is the footer menu G0; once the
  // earlier `down` action moved the turn to 1, the released reload is the
  // cleared idle screen G1 (null -> the default snapshotOf factory).
  host.snapshotFor = (address, turn) => (turn === 0 ? footerMenuSnapshot(address, 0, 3) : null);
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);

  // Link 0: a manual Down pill; its action lands (turn -> 1) but its reload is held.
  host.holdingSnapshots = true;
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.heldSnapshots, 1, "the Down action's reload is held");

  // The choice is clicked against the still-shown M0 footer; its link queues
  // behind link 0's held reload.
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "the choice link waits its turn: no POST yet");
  assert.equal(chords(host, "2", "enter").length, 0);

  // Release the reload: link 0 lands the idle G1 screen; link 1 then binds and
  // the click-time G0 pin mismatches -> clean changed-screen refusal, zero POST.
  host.releaseSnapshots();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "the pinned choice is refused, never sent against G1");
  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [{ action: "send_keys", keys: ["down"], expected_guard: host.guardAfter(0) }],
  );
  assert.equal(chords(host, "2", "enter").length, 0);
  assert.equal(host.conflicts(), 0);
  assert.match(
    said(view, "alert").join("\n"),
    /点击时的选项画面已变化/,
    "the operator sees the choice-specific changed-screen banner",
  );
  await view.unmount();
});

test("R2 rendered: the direct intent sends send_text with the click screen guard under the restored policy table", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  await chooseDirectIntent(view);
  await view.type(draftField(view), "please run the suite");
  await view.click(sendButton(view));

  assert.equal(host.actions.length, 1);
  assert.deepEqual(host.actions[0].action, {
    action: "send_text",
    text: "please run the suite",
    policy: { kind: "only_if", expected_guard: host.guardAfter(0) },
  });
  assert.equal(host.actions[0].status, 200);
  assert.equal(host.conflicts(), 0);
  assert.equal(draftField(view).value, "", "the sent draft is released");
  await view.unmount();
});

test("R2 rendered: the screen-check switch guards an auto dispatch, then locks off for the plain queue intent", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const switchButton = view.button(QUEUE_EXPECTED_GUARD);
  assert.equal(switchButton.getAttribute("aria-checked"), "false");
  assert.equal(switchButton.hasAttribute("disabled"), false, "auto intent + a live guard: switch is available");

  await view.click(switchButton);
  assert.equal(view.button(QUEUE_EXPECTED_GUARD).getAttribute("aria-checked"), "true");
  await view.type(draftField(view), "auto guarded please");
  fire(draftField(view), "keydown", { key: "Enter" });
  await settle();
  await settle();

  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(host.deliveries[0].body.expected_guard, host.guardAfter(0), "auto carries the screen guard");
  assert.equal(draftField(view).value, "");
  assert.equal(host.conflicts(), 0);

  // Switch to the plain durable queue intent: the stored preference stays on,
  // but the effective switch is forced off and disabled with the queue reason.
  const intentGroup = radioGroup(view, "发送方式");
  await view.click(radioByValue(intentGroup, "queue"));
  const lockedSwitch = view.button(QUEUE_EXPECTED_GUARD);
  assert.equal(lockedSwitch.hasAttribute("disabled"), true, "queue mode locks the screen check");
  assert.equal(lockedSwitch.getAttribute("aria-checked"), "false", "the effective checked state is off");
  assert.match(lockedSwitch.getAttribute("title") ?? "", /排队模式走持久队列投递/);

  await view.type(draftField(view), "durable only");
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(host.deliveries[1].body.mode, "queue");
  assert.equal(
    host.deliveries[1].body.expected_guard,
    undefined,
    "the Rust-forbidden expected_guard is absent on plain queue dispatch",
  );
  assert.equal(draftField(view).value, "");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R2 rendered: the draft textarea never sends on IME commit, a key repeat or a disabled send, and Shift+Enter keeps newline", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const draft = draftField(view);

  // Empty draft -> the send is disabled, but Enter is still swallowed first so
  // it cannot insert a newline or bump the draft store.
  const disabledEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(disabledEnter.defaultPrevented, true, "disabled-send Enter is preventDefaulted");
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "hold me");
  const repeatEnter = fire(draft, "keydown", { key: "Enter", repeat: true });
  assert.equal(repeatEnter.defaultPrevented, true, "a held repeat is swallowed before the send gate");
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "hold me", "the repeat did not clear or submit the draft");

  // Shift+Enter is the native newline: the handler leaves it alone.
  const shiftEnter = fire(draft, "keydown", { key: "Enter", shiftKey: true });
  assert.equal(shiftEnter.defaultPrevented, false, "Shift+Enter keeps the textarea newline");
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "");

  // IME composition: the composing Enter (and the commit Enter right after
  // compositionend, inside the 50 ms guard window) belongs to the IME.
  fire(draft, "compositionstart");
  const imeEnter = fire(draft, "keydown", { key: "Enter", isComposing: true });
  assert.equal(imeEnter.defaultPrevented, false, "an IME-composing Enter is not swallowed");
  fire(draft, "compositionend");
  const commitEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(commitEnter.defaultPrevented, false, "the post-composition commit Enter is not sent inside the 50 ms guard window");
  const processKey = fire(draft, "keydown", { key: "Process" });
  assert.equal(processKey.defaultPrevented, false, "key === Process is an IME key");
  const keyCode229 = fire(draft, "keydown", { key: "Enter", keyCode: 229 });
  assert.equal(keyCode229.defaultPrevented, false, "keyCode 229 is an IME key");
  assert.equal(host.deliveries.length, 0);

  // After the composition window expires a plain Enter sends normally.
  await new Promise((resolve) => setTimeout(resolve, 60));
  await view.type(draft, "after ime");
  const plainEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(plainEnter.defaultPrevented, true);
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1, "normal Enter after IME still dispatches");
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(draftField(view).value, "");
  await view.unmount();
});

test("R2 rendered: the Keys drawer follows the prompt, a manual close survives refreshes, and the override clears on prompt/terminal change", async () => {
  const host = terminalHost(["t1"]);
  let menuMode: "menu" | "idle" = "menu";
  host.snapshotFor = (address, turn) => (menuMode === "menu" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");
  const chordFields = () =>
    view.container.findAll((element) => element.getAttribute("aria-label") === CHORD_DRAFT);
  const toggle = () => view.button(KEYS_DRAWER_TOGGLE);

  // The blocked menu with choices auto-opens the drawer with no toggle click.
  assert.equal(toggle().getAttribute("aria-expanded"), "true");
  assert.equal(chordFields().length, 1);

  // A manual close is an override that survives a refresh while the prompt stays.
  await view.click(toggle());
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(chordFields().length, 0);
  await view.click(view.button(REFRESH));
  await settle();
  assert.equal(toggle().getAttribute("aria-expanded"), "false", "the manual close survives a same-prompt refresh");
  assert.equal(chordFields().length, 0);

  // The prompt clears: the override is reset and the drawer stays collapsed.
  menuMode = "idle";
  await view.click(view.button(REFRESH));
  await settle();
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(chordFields().length, 0);

  // The prompt returns: with the override cleared the drawer auto-opens again.
  menuMode = "menu";
  await view.click(view.button(REFRESH));
  await settle();
  assert.equal(toggle().getAttribute("aria-expanded"), "true", "the returning prompt auto-opens the drawer");
  assert.equal(chordFields().length, 1);
  await view.unmount();
});

test("R2 rendered: a manual Keys-drawer close resets on terminal switch and the new terminal's prompt drives it", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) =>
    address === "t1" ? footerMenuSnapshot(address, turn, 3) : null;
  const view = await mountConsole(host, "t1");
  const chordFields = () =>
    view.container.findAll((element) => element.getAttribute("aria-label") === CHORD_DRAFT);
  const toggle = () => view.button(KEYS_DRAWER_TOGGLE);

  assert.equal(toggle().getAttribute("aria-expanded"), "true", "t1's menu auto-opens the drawer");
  await view.click(toggle());
  assert.equal(toggle().getAttribute("aria-expanded"), "false", "operator manually closes it");

  // Switch to the idle t2: the address change clears the override; t2 has no prompt.
  await view.click(view.terminal("t2"));
  await settle();
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(chordFields().length, 0);

  // Back to t1's menu: the terminal switch reset the override, so it auto-opens.
  await view.click(view.terminal("t1"));
  await settle();
  assert.equal(toggle().getAttribute("aria-expanded"), "true", "returning to the prompted terminal auto-opens");
  assert.equal(chordFields().length, 1);
  await view.unmount();
});

// ---------------------------------------------------------------------------
// R3 surgical fixes (Codex High CR R2): footer authority over Case B, the
// strict single clean line-ordered menu block, and the exited-terminal
// roving-tab stop.
// ---------------------------------------------------------------------------

test("R3 rendered: a stray transcript `3.` above a live [1-2] footer is disabled with guidance; in-footer digits still send", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => strayFooterSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  const stray = choiceButton(view, "Run diagnostics");
  assert.equal(stray.hasAttribute("disabled"), true, "the out-of-footer stray row fails closed");
  assert.equal(stray.getAttribute("data-choice-index"), "3");
  const strayTitle = stray.getAttribute("title") ?? "";
  assert.match(strayTitle, /无法从当前选中项推算方向键序列/);
  assert.match(strayTitle, /终端按键 \/ 接管/, "the tooltip points at the Keys / Takeover drawer");

  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "Option 2 is inside the live [1-2] footer");
  assert.equal(option2.getAttribute("data-choice-index"), "2");
  await view.click(option2);

  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "the footer is authoritative: Option 2 sends [2, Enter] on G0 and the stray 3 never falls through to a walk",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R3 rendered: a mixed unnumbered glyph row makes the whole arrow menu fail closed with guidance and no POST", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => mixedGlyphMenuSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  for (const label of ["Alpha", "Beta", "Gamma"]) {
    const button = choiceButton(view, label);
    assert.equal(button.hasAttribute("disabled"), true, `${label} is disabled when a glyph-only row is mixed in`);
    assert.match(button.getAttribute("title") ?? "", /无法从当前选中项推算方向键序列/);
  }
  const glyph = choiceButton(view, "glyph-only row");
  assert.equal(glyph.hasAttribute("disabled"), true, "the unnumbered glyph row itself is disabled");
  assert.equal(glyph.getAttribute("data-choice-index"), "");
  assert.match(glyph.getAttribute("title") ?? "", /终端按键 \/ 接管/);
  assert.equal(host.actions.length, 0, "no choice chord is sent for a non-canonical menu");
  assert.equal(host.deliveries.length, 0);
  await view.unmount();
});

test("R3 rendered: on an exited terminal the disabled active auto parks the tab stop on queue, which clicks through to a durable dispatch", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...snapshotOf(address, turn),
    live_state: { state: "exited", cause: { kind: "code", code: 0 } },
  });
  const view = await mountConsole(host, "t1");
  const group = radioGroup(view, "发送方式");
  const auto = radioByValue(group, "auto");
  const queue = radioByValue(group, "queue");

  assert.equal(auto.getAttribute("aria-checked"), "true", "the default intent is still auto");
  assert.equal(auto.hasAttribute("disabled"), true, "auto needs the live PTY and is disabled after exit");
  assert.equal(tabIndexOf(auto), -1, "the disabled active radio no longer owns the roving tab stop");
  assert.equal(queue.hasAttribute("disabled"), false, "queue stays enabled on an exited terminal");
  assert.equal(tabIndexOf(queue), 0, "Tab reaches the enabled queue radio (R3 P1-2)");

  queue.focus();
  assert.equal(document.activeElement, queue, "the parked tab stop is focusable");
  await view.click(queue);
  assert.equal(queue.getAttribute("aria-checked"), "true");
  assert.equal(auto.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(queue), 0, "queue remains the tab stop once selected");

  await view.type(draftField(view), "durable after exit");
  await view.click(sendButton(view));
  await settle();
  await settle();

  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "queue");
  assert.equal(
    host.deliveries[0].body.expected_guard,
    undefined,
    "a plain queue dispatch carries no screen guard even though the exited snapshot has one",
  );
  assert.equal(draftField(view).value, "", "the queue draft is released after dispatch");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

// ===========================================================================
// Independent Seed QA — PR #454 Round 3 acceptance suite (qa454-r3-seed).
// Adversarial rendered probes for the R3 matrix: click-time guard pinning,
// exited keyboard/Queue vs screenCheck, the IME 50 ms boundary, real 2 s
// poll-driven drawer behaviour, and the presentation-only Fit/1:1 contract.
// ===========================================================================

/** Real wall-clock wait (the console's own polls run on unref'd timers). */
function qa454Sleep(ms: number): Promise<void> {
  return new Promise<void>((resolve) => setTimeout(resolve, ms));
}

test("QA454-R3-seed-render-A: a choice pinned across a held guard-moving reload is refused with ZERO choice POST; the reopened drawer's next pill binds the fresh guard", async () => {
  const host = terminalHost(["t1"]);
  // G0 is a live [1-2] footer menu at click time; every later turn falls back
  // to the cleared idle screen (G1, then G2).
  host.snapshotFor = (address, turn) =>
    turn === 0 ? footerMenuSnapshot(address, 0, 2) : null;
  const view = await mountConsole(host, "t1");
  await openKeysDrawer(view);

  // Link 0: a drawer Down pill POSTs on G0 (turn -> 1) but its post-action
  // snapshot reload is held, so the shown screen stays the G0 menu.
  host.holdingSnapshots = true;
  await view.click(view.button("down"));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.actions[0].action.expected_guard, host.guardAfter(0));
  assert.equal(host.heldSnapshots, 1);

  // The Option 2 choice is clicked against the still-shown G0 footer; its
  // serialized link queues behind link 0's held reload.
  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "the G0 footer choice is clickable");
  await view.click(option2);
  assert.equal(host.actions.length, 1, "the pinned choice waits its chain turn");
  assert.equal(chords(host, "2", "enter").length, 0, "the [2, Enter] chord has not POSTed");

  // Release: link 0 lands the G1 idle screen; the queued choice re-binds to
  // G1 while its click pin is G0 -> client-side refusal, zero extra POST.
  host.releaseSnapshots();
  await settle();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "only link 0 ever reached the host");
  assert.equal(chords(host, "2", "enter").length, 0, "the pinned choice never sends its chord");
  assert.equal(host.conflicts(), 0, "the mismatch is refused client-side, not a 409");
  assert.match(
    said(view, "alert").join("\n"),
    /点击时的选项画面已变化/,
    "the choice-specific changed-screen banner is shown",
  );

  // The prompt cleared (G1 idle) so the drawer auto-collapsed. Reopen it and
  // send a fresh shortcut pill: it must bind the NEW guard G1 and POST 200.
  await openKeysDrawer(view);
  const freshDown = view.button("down");
  assert.equal(freshDown.hasAttribute("disabled"), false, "the fresh-guard pill is enabled on G1");
  await view.click(freshDown);
  await settle();
  await settle();
  assert.equal(host.actions.length, 2, "the reopened drawer's pill is a new action");
  assert.deepEqual(host.actions[1].action, {
    action: "send_keys",
    keys: ["down"],
    expected_guard: host.guardAfter(1),
  });
  assert.equal(host.actions[1].status, 200);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("QA454-R3-seed-render-B: a styled direct send pinned across a held guard-moving reload is refused with zero send_text and keeps the draft; resend binds G1", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1"); // live styled idle G0
  await openKeysDrawer(view);
  await chooseDirectIntent(view);
  const draft = draftField(view);
  await view.type(draft, "qa direct pinned text");

  // Link 0: an Enter shortcut pill on the G0 screen POSTs (turn -> 1) and its
  // reload is held so the screen on show remains G0.
  host.holdingSnapshots = true;
  await view.click(view.button("enter"));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.actions[0].action.expected_guard, host.guardAfter(0));
  assert.equal(host.heldSnapshots, 1);

  // The direct Send is clicked against G0 and queues behind the held reload.
  await view.click(sendButton(view));
  assert.equal(host.actions.length, 1, "the direct text waits its chain turn");
  assert.equal(
    host.actions.some((sent) => sent.action.action === "send_text"),
    false,
    "no send_text POST while the pin is unresolved",
  );

  // The held reload lands G1; the click-time G0 pin mismatches -> clean
  // changed-screen refusal with no POST and the draft retained verbatim.
  host.releaseSnapshots();
  await settle();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "the pinned text adds no POST");
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.conflicts(), 0);
  assert.match(
    said(view, "alert").join("\n"),
    /点击发送时的屏幕版本已变化，文本未发送/,
    "the direct-send changed-screen banner is shown",
  );
  assert.equal(draft.value, "qa direct pinned text", "the refused draft is preserved, not released");

  // Re-send the preserved draft on the landed G1 screen: the new click pins
  // G1 and the guarded send leaves.
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.actions.length, 2);
  assert.equal(host.actions[1].action.action, "send_text");
  assert.equal(host.actions[1].status, 200);
  const policy = (host.actions[1].action as TuiAction & { policy: { kind: string; expected_guard?: string } }).policy;
  assert.equal(policy.kind, "only_if");
  assert.equal(policy.expected_guard, host.guardAfter(1));
  assert.equal(draftField(view).value, "", "the accepted draft is released");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("QA454-R3-seed-render-C1: on an exited terminal the tab stop parks on queue; the screen-check switch is disabled/checked-false and the queue body has no expected_guard key", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...snapshotOf(address, turn),
    live_state: { state: "exited", cause: { kind: "code", code: 0 } },
  });
  const view = await mountConsole(host, "t1");
  const group = radioGroup(view, "发送方式");
  const auto = radioByValue(group, "auto");
  const queue = radioByValue(group, "queue");
  const steer = radioByValue(group, "steer");
  const direct = radioByValue(group, "direct");

  assert.equal(auto.getAttribute("aria-checked"), "true", "the default intent is still auto");
  for (const radio of [auto, steer, direct]) {
    assert.equal(radio.hasAttribute("disabled"), true, "auto/steer/direct need the live PTY after exit");
    assert.equal(tabIndexOf(radio), -1, "disabled radios own no roving tab stop");
  }
  assert.equal(queue.hasAttribute("disabled"), false, "queue stays enabled after exit");
  assert.equal(tabIndexOf(queue), 0, "Tab reaches the parked queue radio");
  queue.focus();
  assert.equal(document.activeElement, queue, "the parked stop is focusable");

  // The guard switch is unavailable on an exited screen (no live guard) and
  // reports the effective off state even though the raw preference is false.
  const switchBefore = view.button(QUEUE_EXPECTED_GUARD);
  assert.equal(switchBefore.getAttribute("role"), "switch");
  assert.equal(switchBefore.getAttribute("aria-checked"), "false");
  assert.equal(switchBefore.hasAttribute("disabled"), true);

  await view.click(queue);
  assert.equal(queue.getAttribute("aria-checked"), "true");
  assert.equal(auto.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(queue), 0, "queue keeps the tab stop once selected");
  const switchAfter = view.button(QUEUE_EXPECTED_GUARD);
  assert.equal(switchAfter.hasAttribute("disabled"), true, "queue intent locks the screen check");
  assert.equal(switchAfter.getAttribute("aria-checked"), "false");
  assert.match(switchAfter.getAttribute("title") ?? "", /排队模式走持久队列投递/);

  await view.type(draftField(view), "qa exited queue only");
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1);
  const delivery = host.deliveries[0];
  assert.equal(delivery.status, 200);
  assert.equal(delivery.body.mode, "queue");
  assert.equal(
    Object.prototype.hasOwnProperty.call(delivery.body, "expected_guard"),
    false,
    "the plain queue wire body omits expected_guard entirely (Rust forbids it in mode=queue)",
  );
  assert.equal(draftField(view).value, "");
  assert.equal(host.conflicts(), 0);
  assert.equal(host.actions.length, 0, "no guarded TUI action is attempted on the exited terminal");
  await view.unmount();
});

test("QA454-R3-seed-render-C2: the screen-check preference survives a queue detour and restores a CURRENT guard on auto and steer", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1"); // live styled idle G0
  const group = radioGroup(view, "发送方式");
  const guardSwitch = () => view.button(QUEUE_EXPECTED_GUARD);

  // Turn the stored preference on while on the default auto intent.
  assert.equal(guardSwitch().getAttribute("aria-checked"), "false");
  await view.click(guardSwitch());
  assert.equal(guardSwitch().getAttribute("aria-checked"), "true");
  assert.equal(guardSwitch().hasAttribute("disabled"), false);

  // Detour through plain queue: the effective switch locks off and the
  // delivery carries no guard. The queue delivery rotates the host turn G0->G1.
  await view.click(radioByValue(group, "queue"));
  assert.equal(guardSwitch().hasAttribute("disabled"), true);
  assert.equal(guardSwitch().getAttribute("aria-checked"), "false");
  await view.type(draftField(view), "qa queue detour");
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "queue");
  assert.equal(
    Object.prototype.hasOwnProperty.call(host.deliveries[0].body, "expected_guard"),
    false,
  );
  await settle();
  await settle(); // the post-dispatch force-refresh lands the G1 screen

  // Back to auto: the stored preference is restored (enabled + checked) and
  // the next guarded dispatch binds the CURRENT guard G1, not the stale G0.
  await view.click(radioByValue(group, "auto"));
  assert.equal(guardSwitch().hasAttribute("disabled"), false);
  assert.equal(guardSwitch().getAttribute("aria-checked"), "true");
  const guardAuto = boundGuard(view);
  assert.ok(guardAuto, "the workbench names its live bound guard after the refresh");
  assert.equal(guardAuto, host.guardAfter(1), "the bound guard rotated with the queue delivery");
  await view.type(draftField(view), "qa auto restored");
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(host.deliveries[1].body.mode, "auto");
  assert.equal(host.deliveries[1].body.expected_guard, guardAuto);
  assert.equal(host.conflicts(), 0);
  await settle();
  await settle(); // the auto delivery rotates G1->G2 and its refresh lands

  // Steer restores the same preference and binds the newest guard G2.
  await view.click(radioByValue(group, "steer"));
  assert.equal(guardSwitch().hasAttribute("disabled"), false);
  assert.equal(guardSwitch().getAttribute("aria-checked"), "true");
  const guardSteer = boundGuard(view);
  assert.ok(guardSteer);
  assert.equal(guardSteer, host.guardAfter(2));
  await view.type(draftField(view), "qa steer restored");
  await view.click(sendButton(view));
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 3);
  assert.equal(host.deliveries[2].status, 200);
  assert.equal(host.deliveries[2].body.mode, "steer");
  assert.equal(host.deliveries[2].body.expected_guard, guardSteer);
  assert.equal(host.conflicts(), 0);
  assert.equal(draftField(view).value, "");
  await view.unmount();
});

test("QA454-R3-seed-render-D: the IME commit window is a strict 50ms boundary; Process/229/repeat/disabled Enter are swallowed; Shift+Enter is free; the preserved draft sends after the window", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const draft = draftField(view);

  // Empty draft -> send disabled, but plain Enter is preventDefaulted first so
  // it cannot insert a newline or bump the draft store.
  const emptyEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(emptyEnter.defaultPrevented, true);
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "qa ime boundary");

  // A held repeat with text is swallowed before the send gate; draft preserved.
  const repeatEnter = fire(draft, "keydown", { key: "Enter", repeat: true });
  assert.equal(repeatEnter.defaultPrevented, true);
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "qa ime boundary");

  // Shift+Enter is the native newline: the handler leaves it untouched.
  const shiftEnter = fire(draft, "keydown", { key: "Enter", shiftKey: true });
  assert.equal(shiftEnter.defaultPrevented, false);
  assert.equal(host.deliveries.length, 0);

  // WebKit/IME key signals are never treated as send.
  fire(draft, "compositionstart");
  const composingEnter = fire(draft, "keydown", { key: "Enter", isComposing: true });
  assert.equal(composingEnter.defaultPrevented, false);
  fire(draft, "compositionend");
  const processKey = fire(draft, "keydown", { key: "Process" });
  assert.equal(processKey.defaultPrevented, false);
  const keyCode229 = fire(draft, "keydown", { key: "Enter", keyCode: 229 });
  assert.equal(keyCode229.defaultPrevented, false);

  // ~20 ms after compositionend: inside the 50 ms guard window the confirming
  // Enter belongs to the IME — not prevented, no send, draft untouched.
  await qa454Sleep(20);
  const insideWindow = fire(draft, "keydown", { key: "Enter" });
  assert.equal(insideWindow.defaultPrevented, false, "Enter inside the 50ms post-composition window is suppressed");
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "qa ime boundary");

  // ~65+ ms after compositionend: outside the window the plain Enter is ours:
  // preventDefault and submit the preserved draft.
  await qa454Sleep(45);
  const outsideWindow = fire(draft, "keydown", { key: "Enter" });
  assert.equal(outsideWindow.defaultPrevented, true, "Enter past the 50ms window submits");
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(host.deliveries[0].body.text, "qa ime boundary");
  assert.equal(draftField(view).value, "", "the preserved draft is released after the boundary send");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("QA454-R3-seed-render-E: a manual drawer close survives REAL 2s snapshot polls; poll-driven prompt transitions auto-open and auto-collapse it", async () => {
  const host = terminalHost(["t1"]);
  let menuMode: "menu" | "idle" = "menu";
  host.snapshotFor = (address, turn) =>
    menuMode === "menu" ? footerMenuSnapshot(address, turn, 2) : null;
  const view = await mountConsole(host, "t1");
  // Track 2B defaults the console to the @xterm Live observe layer, which
  // stretches the snapshot underlay poll to SNAPSHOT_POLL_LIVE_MS (5s). This
  // timing contract exercises the classic SNAPSHOT_POLL_MS (2s) cadence, so
  // switch to Snapshot mode before the first real-time wait. The MiniDom
  // harness has no ResizeObserver, so the xterm viewport never boots here;
  // the snapshot <pre> remains the rendered screen.
  const snapshotModeToggle = view.container.find(
    "observe Snapshot mode toggle",
    (element) =>
      element.nodeName === "BUTTON" &&
      element.getAttribute("data-observe-mode") === "snapshot",
  );
  await view.click(snapshotModeToggle);
  const chordFields = () =>
    view.container.findAll((element) => element.getAttribute("aria-label") === CHORD_DRAFT);
  const toggle = () => view.button(KEYS_DRAWER_TOGGLE);
  const snapshotReads = () =>
    host.timeline.filter((entry) => entry === "snapshot of t1 read").length;

  // The blocked menu auto-opens the drawer on the first screen.
  assert.equal(toggle().getAttribute("aria-expanded"), "true");
  assert.equal(chordFields().length, 1);
  const readsAtStart = snapshotReads();
  assert.ok(readsAtStart >= 1, "the initial snapshot was read");

  // Operator manually closes the drawer.
  await view.click(toggle());
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(chordFields().length, 0);

  // Let a genuine SNAPSHOT_POLL_MS (2000ms) interval fire — no Refresh click.
  // The same menu is re-read; the manual override must survive the poll.
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsAtStart, "a 2s interval poll re-read the snapshot");
  assert.equal(toggle().getAttribute("aria-expanded"), "false", "the manual close survives the 2s poll");
  assert.equal(chordFields().length, 0);

  // The next poll lands the cleared idle screen: the prompt transition clears
  // the override and the drawer remains collapsed.
  menuMode = "idle";
  const readsBeforeIdlePoll = snapshotReads();
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsBeforeIdlePoll, "the idle screen arrived via a poll");
  assert.equal(toggle().getAttribute("aria-expanded"), "false");
  assert.equal(chordFields().length, 0);

  // The menu returns via a poll: with no manual override the drawer AUTO-OPENS
  // without any toggle click.
  menuMode = "menu";
  const readsBeforeMenuPoll = snapshotReads();
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsBeforeMenuPoll, "the returning menu arrived via a poll");
  assert.equal(toggle().getAttribute("aria-expanded"), "true", "the poll-driven prompt auto-opens the drawer");
  assert.equal(chordFields().length, 1);

  // The prompt clears again via a poll: the auto-opened drawer collapses.
  menuMode = "idle";
  const readsBeforeClearPoll = snapshotReads();
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsBeforeClearPoll, "the cleared screen arrived via a poll");
  assert.equal(toggle().getAttribute("aria-expanded"), "false", "the auto-opened drawer collapses when the prompt clears");
  assert.equal(chordFields().length, 0);

  assert.equal(host.actions.length, 0, "polls and drawer toggles send no actions");
  assert.equal(host.deliveries.length, 0);
  await view.unmount();
});

test("QA454-R3-seed-render-F: Fit/1:1 is a presentation-only roving radio with zero wire mutations; the font math is the half-floor clamp contract", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const widthGroup = radioGroup(view, "屏幕宽度模式");
  const fit = radioByValue(widthGroup, "fit");
  const oneToOne = radioByValue(widthGroup, "one-to-one");

  assert.equal(fit.getAttribute("aria-checked"), "true", "Fit is the default width mode");
  assert.equal(oneToOne.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(fit), 0, "the active Fit radio owns the roving tab stop");
  assert.equal(tabIndexOf(oneToOne), -1);

  await view.click(oneToOne);
  assert.equal(oneToOne.getAttribute("aria-checked"), "true");
  assert.equal(fit.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(oneToOne), 0, "the tab stop moves to 1:1");
  assert.equal(tabIndexOf(fit), -1);

  await view.click(fit);
  assert.equal(fit.getAttribute("aria-checked"), "true");
  assert.equal(oneToOne.getAttribute("aria-checked"), "false");
  assert.equal(tabIndexOf(fit), 0);

  // Width toggling never touches the wire: no action, no queue delivery and
  // therefore no PTY resize / SIGWINCH.
  assert.equal(host.actions.length, 0);
  assert.equal(host.deliveries.length, 0);

  // The pure Fit contract: largest HALF-PIXEL-FLOORED size in [9.5, 12].
  const fitFont = consoleHelpers.fitScreenFontSize;
  assert.equal(fitFont(720, 120, 0.6), 10, "exact 10px band");
  assert.equal(fitFont(760, 120, 0.6), 10.5, "ideal 10.555 floors to the 10.5 half step");
  assert.equal(fitFont(700, 200, 0.6), 9.5, "an over-wide 200-col line clamps to the 9.5px floor (scroll fallback)");
  assert.equal(fitFont(1440, 80, 0.6), 12, "a narrow column count clamps to the 12px native ceiling");
  assert.equal(fitFont(Number.NaN, 80), 12, "an invalid measurement falls back to 12px");
  assert.equal(fitFont(800, 0), 12, "an invalid column count falls back to 12px");

  // Source contract: the radios only call local setState; the font is inline
  // style on the whitespace-pre screen; the panel has no PTY-resize path.
  const panelSource = readFileSync(
    new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.match(panelSource, /onClick=\{\(\) => setWidthMode\("one-to-one"\)\}/);
  assert.match(panelSource, /onClick=\{\(\) => setWidthMode\("fit"\)\}/);
  assert.match(
    panelSource,
    /className="whitespace-pre font-\[inherit\]"\s+style=\{\{ fontSize: fitFontSize \}\}/,
    "the scaled font is applied as presentation inline style on the pre",
  );
  assert.ok(
    !/SIGWINCH|sigwinch|resizePty|ptyResize|resizeTerminal|resize_terminal|postTerminalResize/.test(panelSource),
    "the screen panel emits no PTY resize / SIGWINCH on width changes",
  );
  assert.ok(
    !/agentActionUrl|postAgentAction|postGlobalAgentAction/.test(panelSource),
    "width toggles never post an agent action",
  );
  await view.unmount();
});

test("toolbar polish: conditional Retry, snapshot-only age, unified split pill, responsive summary strip & active agent count", async () => {
  const active = fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 30_000 });
  const exited = Array.from({ length: 8 }, (_, idx) =>
    fleetAgent(`session_worker_${idx + 1}`, {
      kind: "ended",
      at_ms: Date.now() - (idx + 1) * 60_000,
      end: { how: "stopped" },
    }),
  );
  const fleetRead = { agents: [active, ...exited], error: null, checkedAt: Date.now() };

  // 1. Mobile list view (no terminal selected): summary strip is visible and
  //    counts only the 1 active agent matching the sidebar while includeAll=false.
  const listHost = terminalHost(["t1"]);
  const listView = await mountConsole(listHost, null, { fleet: fleetRead });
  const listStrip = listView.container.find(
    "summary strip on list view",
    (el) => el.getAttribute("data-testid") === "agents-summary-strip",
  );
  assert.doesNotMatch(listStrip.getAttribute("class") ?? "", /\bhidden\b/, "list view shows summary strip");
  assert.ok(listStrip.textContent.includes("智能体 1"), `strip counts 1 active agent: ${listStrip.textContent}`);
  assert.ok(listView.container.textContent.includes("智能体 (1)"), "sidebar also shows 1 active agent");
  assert.ok(listView.container.textContent.includes("另有 8 个已退出的智能体"), "sidebar notes 8 exited agents");

  // Toggling Include exited updates both strip and sidebar to 9.
  await listView.click(listView.button("含已退出"));
  assert.ok(listStrip.textContent.includes("智能体 9"), `strip updates to 9 with includeAll: ${listStrip.textContent}`);
  assert.ok(listView.container.textContent.includes("智能体 (9)"), "sidebar updates to (9) with includeAll");
  await listView.unmount();

  // 2. Detail view (terminal selected): summary strip & Include exited hide on
  //    < md mobile detail, back bar omits duplicate address, snapshot mode shows
  //    age & unified split pill without Retry, and fallback live mode reveals Retry.
  const detailHost = terminalHost(["t1"]);
  const detailView = await mountConsole(detailHost, "t1", { fleet: fleetRead });
  const detailStrip = detailView.container.find(
    "summary strip on detail view",
    (el) => el.getAttribute("data-testid") === "agents-summary-strip",
  );
  assert.match(detailStrip.getAttribute("class") ?? "", /\bhidden md:flex\b/, "summary strip hides on < md detail view");
  const includeExitedBtn = detailView.button("含已退出");
  assert.match(includeExitedBtn.getAttribute("class") ?? "", /\bmax-md:hidden\b/, "Include exited hides on < md detail view");

  const mobileBack = detailView.container.find(
    "mobile back button",
    (el) => el.hasAttribute("data-mobile-back"),
  );
  assert.equal(
    mobileBack.parentNode?.textContent.trim(),
    "终端列表",
    "mobile back bar does not repeat selectedAddress above the identity card",
  );

  // Unified split pill contains both standalone and new-tab anchors.
  const splitPill = detailView.container.find(
    "unified standalone split pill",
    (el) => el.hasAttribute("data-standalone-split"),
  );
  const standaloneAnchor = splitPill.find(
    "standalone anchor inside split pill",
    (el) => el.nodeName === "A" && el.hasAttribute("data-open-standalone-terminal"),
  );
  const newTabAnchor = splitPill.find(
    "new-tab anchor inside split pill",
    (el) => el.nodeName === "A" && el.hasAttribute("data-open-terminal-tab"),
  );
  assert.ok(standaloneAnchor && newTabAnchor, "both anchors live inside the split pill");

  // Default Live mode in Node 22+ (typeof WebSocket === "function"):
  // stays in connecting in MiniDom (no ResizeObserver), suppresses snapshot age,
  // and omits Retry while connecting/live.
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-snapshot-age")).length,
    0,
    "live/connecting mode never renders snapshot age next to live pill",
  );
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-attach-retry")).length,
    0,
    "connecting live state omits conditional Retry",
  );

  // Switch to Snapshot mode: age shows, Retry disappears.
  const snapshotToggle = detailView.container.find(
    "observe Snapshot mode toggle",
    (el) => el.nodeName === "BUTTON" && el.getAttribute("data-observe-mode") === "snapshot",
  );
  await detailView.click(snapshotToggle);
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-snapshot-age")).length,
    1,
    "snapshot mode renders snapshot age",
  );
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-attach-retry")).length,
    0,
    "snapshot mode does not render Retry",
  );

  // Switch back to Live: snapshot age disappears again.
  const liveToggle = detailView.container.find(
    "observe Live mode toggle",
    (el) => el.nodeName === "BUTTON" && el.getAttribute("data-observe-mode") === "live",
  );
  await detailView.click(liveToggle);
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-snapshot-age")).length,
    0,
    "live mode suppresses snapshot age after toggling back",
  );

  const panelSource = readFileSync(
    new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    panelSource,
    /attachGateOpen && \(effectiveAttach\.kind === "fallback" \|\| effectiveAttach\.kind === "reconnecting"\) && \(/,
    "Retry renders strictly on fallback or reconnecting",
  );
  assert.match(
    panelSource,
    /!observeLive && scopedSnapshotState\.kind === "ready" && \(/,
    "snapshot age renders strictly in snapshot mode",
  );
  await detailView.unmount();
});
