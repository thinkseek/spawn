// A DOM small enough to read, and just large enough for react-dom's
// createRoot to render into: a tree of nodes, attributes, listeners, and
// events that travel capture-then-bubble. No layout, no CSS, no parser.
// Shared by the tests that mount real React 19 roots (agentsConsoleRendered,
// frameworkW5Hardening, storePoll, triage). Import no React here: each test
// sets `NODE_ENV` before its own first react import.

type Listener = (event: MiniEvent) => void;

export interface MiniEvent {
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

  // react-dom's commit phase writes `textContent` (e.g. clearing a host
  // node before a text commit); without this setter the assignment throws
  // "only a getter" and aborts the whole root commit.
  set textContent(text: string) {
    for (const child of [...this.childNodes]) this.removeChild(child);
    if (text && this.ownerDocument) this.appendChild(this.ownerDocument.createTextNode(text));
  }
}

/** A text (3) or comment (8) node: its text is its `nodeValue`. */
class MiniCharacterData extends MiniNode {
  nodeValue: string;

  constructor(nodeType: 3 | 8, text: string, ownerDocument: MiniDocument) {
    super(nodeType, nodeType === 3 ? "#text" : "#comment", ownerDocument);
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

/** Match the small selector dialect react-dom's hoisted-style lookups, the
 * framework views and the triage guard use: comma lists, optional tag, and
 * `[attr]` / `[attr="v"]` / `[attr='v']` / `[attr~="v"]`. Anything else
 * throws instead of matching wrongly. */
function matchesSelector(element: MiniElement, selector: string): boolean {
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

export class MiniElement extends MiniNode {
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
  #defaultValue = "";
  // react-dom mounts a controlled <textarea>'s text through `defaultValue`;
  // as in a browser, an unedited control shows its default as its value.
  get defaultValue(): string {
    return this.#defaultValue;
  }
  set defaultValue(next: string) {
    this.#defaultValue = next;
    if (this.value === "") this.value = next;
  }
  isContentEditable = false;

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
    if (VALUE_TAGS.has(tag)) this.value = "";
  }

  // MiniDom has no native <option> selectedness / single-select deselection.
  // react-dom's select commit (`updateOptions`) only marks the matching
  // <option> `selected = true` and relies on the browser to clear its
  // siblings; emulate that invariant here so a select's effective value
  // (resolved from the selected option) matches a real browser across
  // controlled value changes and option removal.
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

  /** Browser `closest`: this element first, then ancestors; null at the root. */
  closest(selector: string): MiniElement | null {
    for (let node: MiniNode | null = this; node instanceof MiniElement; node = node.parentNode) {
      if (matchesSelector(node, selector)) return node;
    }
    return null;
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

  createTextNode(text: string): MiniNode {
    return new MiniCharacterData(3, text, this);
  }

  createComment(text: string): MiniNode {
    return new MiniCharacterData(8, text, this);
  }

  querySelectorAll(selector: string): MiniElement[] {
    return descendantElements(this).filter((element) => matchesSelector(element, selector));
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

  clear(): void {
    this.#items.clear();
  }
}

/** Timers that never keep the test process alive: views poll on intervals,
 * and a test that ends must not wait for them. */
function unrefTimer<A extends unknown[]>(start: (...args: A) => NodeJS.Timeout) {
  return (...args: A) => start(...args).unref();
}

export class MiniWindow extends MiniEventTarget {
  document: MiniDocument;
  /** The event being dispatched; react-dom reads its type to rank the update. */
  event: MiniEvent | undefined = undefined;
  // react-dom walks into iframes with `instanceof win.HTMLIFrameElement`.
  HTMLIFrameElement = class HTMLIFrameElement {};
  // react-dom gates its native composition plugin on
  // `canUseCompositionEvent = canUseDOM && "CompositionEvent" in window`;
  // without the constructor it never dispatches onCompositionStart/End.
  // The plain event objects `miniFire` builds carry every field the handlers read.
  CompositionEvent = class CompositionEvent {};
  location = { href: "http://mini.test/", search: "", hash: "" };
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
export function installMiniDom(): MiniWindow {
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
export function miniFire(target: MiniElement, type: string, init: Record<string, unknown> = {}): MiniEvent {
  const window = target.ownerDocument?.defaultView;
  if (!window) throw new Error("miniFire: the target has no window");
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

/** Let React's scheduler (which works in `setImmediate` turns here) and every
 * queued microtask reach a standstill. */
export async function miniSettle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}
