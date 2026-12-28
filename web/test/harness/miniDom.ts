// Minimal DOM for mounting real React 19 roots in Node tests (no layout/CSS/React import).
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

const listenerKey = (type: string, options?: boolean | { capture?: boolean }) =>
  `${type}:${typeof options === "boolean" ? options : Boolean(options?.capture)}`;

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
  deliver(event: MiniEvent, capture: boolean): void {
    for (const listener of [...(this.#listeners.get(`${event.type}:${capture}`) ?? [])]) listener(event);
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
  get firstChild(): MiniNode | null { return this.childNodes[0] ?? null; }
  get lastChild(): MiniNode | null { return this.childNodes[this.childNodes.length - 1] ?? null; }
  get nextSibling(): MiniNode | null {
    const siblings = this.parentNode?.childNodes ?? [];
    return siblings[siblings.indexOf(this) + 1] ?? null;
  }
  get isConnected(): boolean {
    let node: MiniNode = this;
    while (node.parentNode) node = node.parentNode;
    return node.nodeType === 9;
  }
  contains(other: MiniNode | null): boolean {
    for (let node = other; node; node = node.parentNode) if (node === this) return true;
    return false;
  }
  appendChild<T extends MiniNode>(child: T): T { return this.insertBefore(child, null); }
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
  get textContent(): string { return this.childNodes.map((c) => c.textContent).join(""); }
  set textContent(text: string) {
    for (const child of [...this.childNodes]) this.removeChild(child);
    if (text && this.ownerDocument) this.appendChild(this.ownerDocument.createTextNode(text));
  }
}

class MiniCharacterData extends MiniNode {
  nodeValue: string;
  constructor(nodeType: 3 | 8, text: string, ownerDocument: MiniDocument) {
    super(nodeType, nodeType === 3 ? "#text" : "#comment", ownerDocument);
    this.nodeValue = text;
  }
  override get textContent(): string { return this.nodeValue; }
  override set textContent(text: string) { this.nodeValue = text; }
}

const HTML_NAMESPACE = "http://www.w3.org/1999/xhtml";
const VALUE_TAGS = new Set(["input", "textarea", "select", "option"]);

const ATTR_TOKEN_RE =
  /^(?:\[([a-zA-Z-]+)(?:([~^$*|]?=)(?:"([^"]*)"|'([^']*)'|([^\]'"]+)))?\]|:not\(\[([a-zA-Z-]+)(?:([~^$*|]?=)(?:"([^"]*)"|'([^']*)'|([^\]'"]+)))?\]\))/;

function matchesSelector(element: MiniElement, selector: string): boolean {
  return selector.split(",").some((raw) => {
    const trimmed = raw.trim();
    const tag = /^([a-zA-Z0-9-]+)/.exec(trimmed)?.[1];
    if (tag && element.nodeName !== tag.toUpperCase()) return false;
    let rest = trimmed.slice(tag?.length ?? 0);
    while (rest.length > 0) {
      const m = ATTR_TOKEN_RE.exec(rest);
      if (!m) throw new Error(`miniDom: unsupported selector ${selector}`);
      rest = rest.slice(m[0].length);
      const negated = m[6] !== undefined;
      const attr = (negated ? m[6] : m[1]) as string;
      const op = (negated ? m[7] : m[2]) ?? "";
      const wanted = (negated ? m[8] ?? m[9] ?? m[10] : m[3] ?? m[4] ?? m[5]) ?? "";
      const value = element.getAttribute(attr);
      let matched = false;
      if (value !== null) {
        if (op === "=") matched = value === wanted;
        else if (op === "~=") matched = value.split(/\s+/).includes(wanted);
        else if (op === "") matched = true;
        else throw new Error(`miniDom: unsupported selector operator ${op} in ${selector}`);
      }
      if (negated ? matched : !matched) return false;
    }
    return true;
  });
}

function descendantElements(root: MiniNode): MiniElement[] {
  const found: MiniElement[] = [];
  const walk = (node: MiniNode) => {
    for (const child of node.childNodes) {
      if (child instanceof MiniElement) { found.push(child); walk(child); }
    }
  };
  walk(root);
  return found;
}

export class MiniElement extends MiniNode {
  tagName: string;
  namespaceURI: string;
  style: Record<string, unknown> = {
    setProperty(this: Record<string, unknown>, name: string, value: string) { this[name] = value; },
  };
  #attributes = new Map<string, string>();
  onclick: unknown = null;
  value?: string;
  #defaultValue = "";
  get defaultValue(): string { return this.#defaultValue; }
  set defaultValue(next: string) {
    this.#defaultValue = next;
    if (this.value === "") this.value = next;
  }
  isContentEditable = false;
  #selected = false;

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
    if (VALUE_TAGS.has(tag)) this.value = "";
  }
  get selected(): boolean { return this.#selected; }
  set selected(next: boolean) {
    this.#selected = Boolean(next);
    if (next && this.nodeName === "OPTION") {
      const parent = this.parentNode;
      if (parent instanceof MiniElement && parent.nodeName === "SELECT" && !(parent as { multiple?: boolean }).multiple) {
        for (const sib of parent.findAll((el) => el.nodeName === "OPTION")) if (sib !== this) sib.selected = false;
      }
    }
  }
  setAttribute(name: string, value: unknown): void {
    this.#attributes.set(name, String(value));
    if (name === "value" && this.nodeName === "OPTION") this.value = String(value);
  }
  setAttributeNS(_ns: string | null, name: string, value: unknown): void { this.setAttribute(name, value); }
  getAttribute(name: string): string | null { return this.#attributes.get(name) ?? null; }
  hasAttribute(name: string): boolean { return this.#attributes.has(name); }
  removeAttribute(name: string): void { this.#attributes.delete(name); }
  removeAttributeNS(_ns: string | null, name: string): void { this.removeAttribute(name); }
  get dataset(): Record<string, string> {
    const data: Record<string, string> = {};
    for (const [k, v] of this.#attributes) {
      if (k.startsWith("data-")) data[k.slice(5).replace(/-([a-z])/g, (_, c: string) => c.toUpperCase())] = v;
    }
    return data;
  }
  get options(): MiniElement[] { return this.findAll((el) => el.nodeName === "OPTION"); }
  focus(): void { if (this.ownerDocument) this.ownerDocument.activeElement = this; }
  blur(): void { if (this.ownerDocument?.activeElement === this) this.ownerDocument.activeElement = this.ownerDocument.body; }
  closest(selector: string): MiniElement | null {
    for (let node: MiniNode | null = this; node instanceof MiniElement; node = node.parentNode) {
      if (matchesSelector(node, selector)) return node;
    }
    return null;
  }
  findAll(accept: (el: MiniElement) => boolean): MiniElement[] { return descendantElements(this).filter(accept); }
  querySelectorAll(selector: string): MiniElement[] {
    return descendantElements(this).filter((el) => matchesSelector(el, selector));
  }
  querySelector(selector: string): MiniElement | null { return this.querySelectorAll(selector)[0] ?? null; }
  find(what: string, accept: (el: MiniElement) => boolean): MiniElement {
    const found = this.findAll(accept);
    if (found.length !== 1) throw new Error(`expected one ${what}, found ${found.length}`);
    return found[0];
  }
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
  createElement(tag: string): MiniElement { return new MiniElement(tag, HTML_NAMESPACE, this); }
  createElementNS(ns: string, tag: string): MiniElement { return new MiniElement(tag, ns, this); }
  createTextNode(text: string): MiniNode { return new MiniCharacterData(3, text, this); }
  createComment(text: string): MiniNode { return new MiniCharacterData(8, text, this); }
  querySelectorAll(selector: string): MiniElement[] {
    return descendantElements(this).filter((el) => matchesSelector(el, selector));
  }
  querySelector(selector: string): MiniElement | null { return this.querySelectorAll(selector)[0] ?? null; }
}

class MiniStorage {
  #items = new Map<string, string>();
  getItem(k: string): string | null { return this.#items.get(k) ?? null; }
  setItem(k: string, v: string): void { this.#items.set(k, String(v)); }
  removeItem(k: string): void { this.#items.delete(k); }
  clear(): void { this.#items.clear(); }
}

const unrefTimer = <A extends unknown[]>(start: (...args: A) => NodeJS.Timeout) =>
  (...args: A) => start(...args).unref();

export class MiniWindow extends MiniEventTarget {
  document: MiniDocument;
  event: MiniEvent | undefined = undefined;
  HTMLIFrameElement = class HTMLIFrameElement {};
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
  getSelection(): { toString(): string } { return { toString: () => "" }; }
}

export function installMiniDom(): MiniWindow {
  const window = new MiniWindow(new MiniDocument());
  for (const [name, value] of Object.entries({
    window, document: window.document, localStorage: window.localStorage, sessionStorage: window.sessionStorage,
  })) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  return window;
}

export function miniFire(target: MiniElement, type: string, init: Record<string, unknown> = {}): MiniEvent {
  const window = target.ownerDocument?.defaultView;
  if (!window) throw new Error("miniFire: the target has no window");
  if (!target.isConnected) throw new Error(`miniFire: the ${type} target is not in the document`);
  let stopped = false;
  const event: MiniEvent = {
    type, target, bubbles: true, cancelable: true, defaultPrevented: false, timeStamp: performance.now(),
    preventDefault() { event.defaultPrevented = true; },
    stopPropagation() { stopped = true; },
    ...init,
  };
  const path: MiniEventTarget[] = [];
  for (let node: MiniNode | null = target; node; node = node.parentNode) path.push(node);
  path.push(window);
  window.event = event;
  try {
    for (const node of [...path].reverse()) if (!stopped) node.deliver(event, true);
    for (const node of path) if (!stopped) node.deliver(event, false);
  } finally {
    window.event = undefined;
  }
  return event;
}

export async function miniSettle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) await new Promise<void>((r) => setImmediate(r));
}
