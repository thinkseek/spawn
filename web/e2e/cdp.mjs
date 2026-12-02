// A real headless Chrome/Chromium driven over the Chrome DevTools Protocol,
// with Node's own built-ins only (`child_process`, `fs`, the global
// `WebSocket` of Node 22+): no package is added for it (web/package.json is
// the dependency set rsi/scenarios/check-web.sh guards).
//
// - `findChrome()` names the browser: `$CHROME_BIN`, then Google Chrome or
//   Chromium where the OS installs them, then `chromium` / `google-chrome` on
//   PATH, then a Chromium the Playwright cache already holds. Null: none.
// - `launchBrowser()` starts it headless on an ephemeral debugging port
//   (`--remote-debugging-port=0`, read back from `DevToolsActivePort`) with a
//   fresh user-data-dir, removed again by `close()`.
// - `Page` is one tab: navigation, waits, real input events (mouse, touch,
//   keys, typed text), layout reads, viewport switching, screenshots, and
//   every console error and uncaught exception the page raised.

import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { delimiter, join } from "node:path";

/** The two viewports every journey runs in. */
export const VIEWPORTS = Object.freeze({
  desktop: Object.freeze({ name: "desktop", width: 1440, height: 900, mobile: false, scale: 1 }),
  mobile: Object.freeze({ name: "mobile", width: 390, height: 844, mobile: true, scale: 3 }),
});

function onPath(name) {
  for (const dir of (process.env.PATH ?? "").split(delimiter)) {
    if (!dir) continue;
    const candidate = join(dir, name);
    if (existsSync(candidate)) return candidate;
  }
  return null;
}

function playwrightChromes() {
  const roots = [
    process.env.PLAYWRIGHT_BROWSERS_PATH,
    join(homedir(), "Library", "Caches", "ms-playwright"),
    join(homedir(), ".cache", "ms-playwright"),
  ].filter(Boolean);
  const found = [];
  for (const root of roots) {
    let entries = [];
    try {
      entries = readdirSync(root).filter((name) => /^chromium(_headless_shell)?-\d+$/.test(name)).sort().reverse();
    } catch {
      continue;
    }
    for (const entry of entries) {
      const base = join(root, entry);
      found.push(
        join(base, "chrome-mac-arm64", "Google Chrome for Testing.app", "Contents", "MacOS", "Google Chrome for Testing"),
        join(base, "chrome-mac", "Google Chrome for Testing.app", "Contents", "MacOS", "Google Chrome for Testing"),
        join(base, "chrome-mac", "Chromium.app", "Contents", "MacOS", "Chromium"),
        join(base, "chrome-linux64", "chrome"),
        join(base, "chrome-linux", "chrome"),
        join(base, "chrome-headless-shell-mac-arm64", "chrome-headless-shell"),
        join(base, "chrome-headless-shell-linux64", "chrome-headless-shell"),
      );
    }
  }
  return found;
}

/** The browser binary to drive, or null when this host has none. */
export function findChrome() {
  const env = process.env.CHROME_BIN?.trim();
  if (env) return existsSync(env) ? env : null;
  const candidates = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    join(homedir(), "Applications", "Google Chrome.app", "Contents", "MacOS", "Google Chrome"),
    onPath("chromium"),
    onPath("chromium-browser"),
    onPath("google-chrome"),
    onPath("google-chrome-stable"),
    ...playwrightChromes(),
  ];
  for (const candidate of candidates) {
    if (!candidate || !existsSync(candidate)) continue;
    // A binary that cannot even print its version (a broken install, a
    // missing shared library on Linux) is no browser.
    const probe = spawnSync(candidate, ["--version"], { encoding: "utf8", timeout: 15_000 });
    if (probe.status === 0) return candidate;
  }
  return null;
}

/** The longest the browser may take to answer one command. */
const COMMAND_TIMEOUT_MS = 20_000;

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitForFile(path, timeoutMs, child) {
  const until = Date.now() + timeoutMs;
  while (Date.now() < until) {
    if (child.exitCode !== null) throw new Error(`the browser exited (${child.exitCode}) before it listened`);
    try {
      const text = readFileSync(path, "utf8");
      const [port, wsPath] = text.split("\n");
      if (port && wsPath) return { port: Number(port), wsPath: wsPath.trim() };
    } catch {
      // Not written yet.
    }
    await sleep(50);
  }
  throw new Error(`the browser wrote no ${path} in ${timeoutMs} ms`);
}

/** One DevTools connection: commands answered by id, events by name (and
 * the flattened session they came from). */
class Connection {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    socket.addEventListener("message", (event) => {
      const message = JSON.parse(String(event.data));
      if (message.id !== undefined) {
        const waiter = this.pending.get(message.id);
        if (!waiter) return;
        this.pending.delete(message.id);
        if (message.error) waiter.reject(new Error(`${waiter.method}: ${message.error.message}`));
        else waiter.resolve(message.result ?? {});
        return;
      }
      for (const listener of this.listeners) listener(message);
    });
    socket.addEventListener("close", () => {
      for (const waiter of this.pending.values()) waiter.reject(new Error(`${waiter.method}: connection closed`));
      this.pending.clear();
    });
  }

  static async open(url) {
    const socket = new WebSocket(url);
    await new Promise((resolve, reject) => {
      socket.addEventListener("open", resolve, { once: true });
      socket.addEventListener("error", () => reject(new Error(`cannot open ${url}`)), { once: true });
    });
    return new Connection(socket);
  }

  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    const message = { id, method, params };
    if (sessionId) message.sessionId = sessionId;
    return new Promise((resolve, reject) => {
      // A command the browser never answers fails the step, not the run.
      const timer = setTimeout(() => {
        if (!this.pending.delete(id)) return;
        reject(new Error(`${method}: no answer in ${COMMAND_TIMEOUT_MS} ms`));
      }, COMMAND_TIMEOUT_MS);
      const done = (fn) => (value) => {
        clearTimeout(timer);
        fn(value);
      };
      this.pending.set(id, { resolve: done(resolve), reject: done(reject), method });
      this.socket.send(JSON.stringify(message));
    });
  }

  on(listener) {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  close() {
    try {
      this.socket.close();
    } catch {
      // Already closed.
    }
  }
}

/** Start the browser headless; `close()` stops it and removes its profile. */
export async function launchBrowser({ binary = findChrome(), timeoutMs = 30_000 } = {}) {
  if (!binary) throw new Error("no Chrome or Chromium on this host");
  const profile = mkdtempSync(join(tmpdir(), "spawn-web-e2e-"));
  const args = [
    "--headless=new",
    "--remote-debugging-port=0",
    `--user-data-dir=${profile}`,
    "--no-first-run",
    "--no-default-browser-check",
    "--disable-background-networking",
    "--disable-background-timer-throttling",
    "--disable-backgrounding-occluded-windows",
    "--disable-renderer-backgrounding",
    "--disable-component-update",
    "--disable-default-apps",
    "--disable-extensions",
    "--disable-sync",
    "--disable-features=Translate,MediaRouter,OptimizationHints",
    "--metrics-recording-only",
    "--mute-audio",
    "--password-store=basic",
    "--use-mock-keychain",
    "--hide-scrollbars",
    "--force-color-profile=srgb",
    "about:blank",
  ];
  // A container's root has no user namespace for the sandbox.
  if (process.platform === "linux" && process.getuid?.() === 0) args.unshift("--no-sandbox");
  const child = spawn(binary, args, { stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk) => {
    stderr = (stderr + chunk).slice(-4_000);
  });
  let closed = false;
  const cleanup = () => {
    if (!closed) {
      closed = true;
      try {
        child.kill("SIGKILL");
      } catch {
        // Gone already.
      }
    }
    rmSync(profile, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
  };
  const onExit = () => cleanup();
  process.once("exit", onExit);
  let connection;
  try {
    const { port, wsPath } = await waitForFile(join(profile, "DevToolsActivePort"), timeoutMs, child);
    connection = await Connection.open(`ws://127.0.0.1:${port}${wsPath}`);
  } catch (cause) {
    cleanup();
    throw new Error(`${cause.message}\n${stderr}`);
  }
  const { product } = await connection.send("Browser.getVersion");
  return {
    binary,
    product,
    connection,
    /** A new tab sized as `viewport` (VIEWPORTS.desktop or .mobile). */
    async newPage(viewport = VIEWPORTS.desktop) {
      const { targetId } = await connection.send("Target.createTarget", { url: "about:blank" });
      const { sessionId } = await connection.send("Target.attachToTarget", { targetId, flatten: true });
      const page = new Page(connection, sessionId, targetId);
      await page.init(viewport);
      return page;
    },
    async close() {
      process.removeListener("exit", onExit);
      try {
        await Promise.race([connection.send("Browser.close"), sleep(2_000)]);
      } catch {
        // Closed with its socket.
      }
      connection.close();
      await Promise.race([new Promise((resolve) => child.once("exit", resolve)), sleep(3_000)]);
      cleanup();
    },
  };
}

const KEYS = {
  Enter: { code: "Enter", keyCode: 13, text: "\r" },
  Escape: { code: "Escape", keyCode: 27 },
  Tab: { code: "Tab", keyCode: 9 },
  Backspace: { code: "Backspace", keyCode: 8 },
  ArrowRight: { code: "ArrowRight", keyCode: 39 },
  ArrowLeft: { code: "ArrowLeft", keyCode: 37 },
};

function describe(target) {
  return typeof target === "string" ? target : JSON.stringify(target);
}

/** The in-page function that finds one element: a CSS selector, or
 * `{ text, selector?, exact? }` (the visible element whose text is that,
 * smallest first), or `{ label }` (aria-label). */
const FIND = `(target) => {
  const visible = (el) => {
    const r = el.getBoundingClientRect();
    const style = getComputedStyle(el);
    return r.width > 0 && r.height > 0 && style.visibility !== "hidden" && style.display !== "none";
  };
  if (typeof target === "string") {
    return [...document.querySelectorAll(target)].find(visible) ?? null;
  }
  if (target.label !== undefined) {
    const sel = target.selector ?? "*";
    return [...document.querySelectorAll(sel)].find((el) => el.getAttribute("aria-label") === target.label && visible(el)) ?? null;
  }
  const want = target.text.replace(/\\s+/g, " ").trim();
  const nodes = [...document.querySelectorAll(target.selector ?? "button, a, [role=tab], [role=radio], h1, h2, h3, p, span, li, div, label, kbd")];
  const hits = nodes.filter((el) => {
    if (!visible(el)) return false;
    const text = (el.innerText ?? el.textContent ?? "").replace(/\\s+/g, " ").trim();
    return target.exact === false ? text.includes(want) : text === want;
  });
  hits.sort((a, b) => (a.innerText ?? "").length - (b.innerText ?? "").length);
  return hits[0] ?? null;
}`;

/** One tab of the browser. */
export class Page {
  constructor(connection, sessionId, targetId) {
    this.connection = connection;
    this.sessionId = sessionId;
    this.targetId = targetId;
    /** Uncaught exceptions and console errors, in order. */
    this.errors = [];
    /** Every console message (`{type, text}`). */
    this.console = [];
    this.viewport = VIEWPORTS.desktop;
    this.unsubscribe = connection.on((message) => {
      if (message.sessionId !== this.sessionId) return;
      if (message.method === "Runtime.exceptionThrown") {
        const details = message.params.exceptionDetails;
        const text = details.exception?.description ?? details.text ?? "uncaught exception";
        this.errors.push({ kind: "pageerror", text });
      } else if (message.method === "Runtime.consoleAPICalled") {
        const text = message.params.args
          .map((arg) => (arg.value !== undefined ? String(arg.value) : (arg.description ?? arg.type)))
          .join(" ");
        this.console.push({ type: message.params.type, text });
        if (message.params.type === "error" || message.params.type === "assert") {
          this.errors.push({ kind: "console.error", text });
        }
      } else if (message.method === "Log.entryAdded") {
        const entry = message.params.entry;
        this.console.push({ type: `log:${entry.level}`, text: `${entry.text} ${entry.url ?? ""}`.trim() });
        if (entry.level === "error" && entry.source !== "network") {
          this.errors.push({ kind: `log:${entry.source}`, text: entry.text });
        }
      }
    });
  }

  send(method, params = {}) {
    return this.connection.send(method, params, this.sessionId);
  }

  async init(viewport) {
    await this.send("Page.enable");
    await this.send("Runtime.enable");
    await this.send("Log.enable");
    await this.send("Page.bringToFront");
    await this.setViewport(viewport);
  }

  /** Size the tab as `viewport`; a mobile one also takes touch input and a
   * coarse pointer, as a phone does. */
  async setViewport(viewport) {
    this.viewport = viewport;
    await this.send("Emulation.setDeviceMetricsOverride", {
      width: viewport.width,
      height: viewport.height,
      deviceScaleFactor: viewport.scale,
      mobile: viewport.mobile,
      screenWidth: viewport.width,
      screenHeight: viewport.height,
    });
    await this.send("Emulation.setTouchEmulationEnabled", { enabled: viewport.mobile, maxTouchPoints: viewport.mobile ? 5 : 1 });
    await this.send("Emulation.setEmulatedMedia", {
      features: [
        { name: "pointer", value: viewport.mobile ? "coarse" : "fine" },
        { name: "any-pointer", value: viewport.mobile ? "coarse" : "fine" },
        { name: "hover", value: viewport.mobile ? "none" : "hover" },
        { name: "prefers-reduced-motion", value: "reduce" },
      ],
    });
  }

  /** Run `fn` (a function, called with JSON `args`, or an expression) in
   * the page; its JSON result. */
  async evaluate(fn, ...args) {
    const expression = typeof fn === "function" ? `(${fn})(...${JSON.stringify(args)})` : fn;
    const { result, exceptionDetails } = await this.send("Runtime.evaluate", {
      expression,
      awaitPromise: true,
      returnByValue: true,
      userGesture: true,
    });
    if (exceptionDetails) {
      throw new Error(`evaluate failed: ${exceptionDetails.exception?.description ?? exceptionDetails.text}`);
    }
    return result.value;
  }

  /** Load `url` and wait for its document to finish loading. */
  async goto(url) {
    const loaded = new Promise((resolve) => {
      const off = this.connection.on((message) => {
        if (message.sessionId === this.sessionId && message.method === "Page.loadEventFired") {
          off();
          resolve();
        }
      });
    });
    const { errorText } = await this.send("Page.navigate", { url });
    if (errorText) throw new Error(`navigate ${url}: ${errorText}`);
    await Promise.race([loaded, sleep(15_000)]);
  }

  /** Wait until `fn(...args)` is truthy in the page; its value. */
  async waitFor(fn, { timeout = 8_000, interval = 40, what = "condition" } = {}, ...args) {
    const until = Date.now() + timeout;
    let last;
    for (;;) {
      try {
        last = await this.evaluate(fn, ...args);
        if (last) return last;
      } catch (cause) {
        last = cause.message;
      }
      if (Date.now() > until) throw new Error(`timed out after ${timeout} ms waiting for ${what} (last: ${JSON.stringify(last)})`);
      await sleep(interval);
    }
  }

  /** The box of the element `target` names, once it is visible. */
  async waitForElement(target, options = {}) {
    return this.waitFor(
      `(${FIND})(${JSON.stringify(target)})?.getBoundingClientRect()?.toJSON() ?? null`,
      { what: describe(target), ...options },
    );
  }

  /** The text is shown somewhere on the page. */
  async waitForText(text, options = {}) {
    return this.waitFor(
      (want) => (document.body?.innerText ?? "").replace(/\s+/g, " ").includes(want),
      { what: `text ${JSON.stringify(text)}`, ...options },
      text,
    );
  }

  /** The element's box (null when none is visible). */
  async rect(target) {
    return this.evaluate(`(${FIND})(${JSON.stringify(target)})?.getBoundingClientRect()?.toJSON() ?? null`);
  }

  /** Whether `target` names a visible element now. */
  async exists(target) {
    return (await this.rect(target)) !== null;
  }

  /** Scroll the element into view and press it where it is, as a person
   * would: a mouse click on a desktop, a tap on a phone. */
  async click(target, options = {}) {
    await this.waitForElement(target, options);
    const box = await this.evaluate(
      `(() => { const el = (${FIND})(${JSON.stringify(target)}); el.scrollIntoView({ block: "nearest", inline: "nearest" }); return el.getBoundingClientRect().toJSON(); })()`,
    );
    const x = box.x + box.width / 2;
    const y = box.y + box.height / 2;
    if (this.viewport.mobile && options.mouse !== true) await this.tapAt(x, y);
    else await this.clickAt(x, y);
    return box;
  }

  async clickAt(x, y) {
    await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
    await this.send("Input.dispatchMouseEvent", { type: "mousePressed", x, y, button: "left", buttons: 1, clickCount: 1 });
    await this.send("Input.dispatchMouseEvent", { type: "mouseReleased", x, y, button: "left", buttons: 0, clickCount: 1 });
  }

  /** A finger's tap, through the browser's own touch pipeline (touch
   * events, pointer events of type touch, then the click). */
  async tapAt(x, y) {
    const point = { x, y, radiusX: 4, radiusY: 4, force: 1, id: 1 };
    await this.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [point] });
    await this.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
  }

  /** Move the mouse over `target` (its hover). */
  async hover(target) {
    const box = await this.waitForElement(target);
    await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", x: box.x + box.width / 2, y: box.y + box.height / 2 });
    return box;
  }

  /** Move the mouse to a point of the page (away from everything). */
  async mouseTo(x, y) {
    await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", x, y });
  }

  /** Drag from one point to another in `steps` moves: a finger on a phone,
   * the left mouse button on a desktop. */
  async drag(from, to, steps = 12) {
    const at = (i) => ({ x: from.x + ((to.x - from.x) * i) / steps, y: from.y + ((to.y - from.y) * i) / steps });
    if (this.viewport.mobile) {
      const point = (p) => ({ ...p, radiusX: 4, radiusY: 4, force: 1, id: 1 });
      await this.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [point(from)] });
      for (let i = 1; i <= steps; i += 1) {
        await this.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [point(at(i))] });
      }
      // Settle before lift so Chromium ends a pan instead of launching a fling
      // that swallows the next tap as a fling-stop.
      await sleep(80);
      await this.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
      return;
    }
    await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", ...from });
    await this.send("Input.dispatchMouseEvent", { type: "mousePressed", ...from, button: "left", buttons: 1, clickCount: 1 });
    for (let i = 1; i <= steps; i += 1) {
      await this.send("Input.dispatchMouseEvent", { type: "mouseMoved", ...at(i), button: "left", buttons: 1 });
    }
    await this.send("Input.dispatchMouseEvent", { type: "mouseReleased", ...to, button: "left", buttons: 0, clickCount: 1 });
  }

  /** Run `source` in every document this tab loads, before its scripts. */
  async beforeLoad(source) {
    await this.send("Page.addScriptToEvaluateOnNewDocument", { source });
  }

  /** Type `text` into the focused element. */
  async type(text) {
    await this.send("Input.insertText", { text });
  }

  /** Press and release a named key (`Enter`, `Escape`, ...). */
  async press(key) {
    const known = KEYS[key] ?? { code: key, keyCode: key.toUpperCase().charCodeAt(0) };
    const base = { key, code: known.code, windowsVirtualKeyCode: known.keyCode, nativeVirtualKeyCode: known.keyCode };
    await this.send("Input.dispatchKeyEvent", { type: "keyDown", ...base, ...(known.text ? { text: known.text } : {}) });
    await this.send("Input.dispatchKeyEvent", { type: "keyUp", ...base });
  }

  /** Save a PNG of what the tab shows. */
  async screenshot(path) {
    const { data } = await this.send("Page.captureScreenshot", { format: "png", captureBeyondViewport: false });
    writeFileSync(path, Buffer.from(data, "base64"));
    return path;
  }

  /** Two animation frames: what a click changed has been laid out. */
  async frames(count = 2) {
    await this.evaluate(
      (n) => new Promise((resolve) => {
        const step = (left) => (left === 0 ? resolve(true) : requestAnimationFrame(() => step(left - 1)));
        step(n);
      }),
      count,
    );
  }

  async close() {
    this.unsubscribe();
    try {
      await this.connection.send("Target.closeTarget", { targetId: this.targetId });
    } catch {
      // The browser went first.
    }
  }
}
