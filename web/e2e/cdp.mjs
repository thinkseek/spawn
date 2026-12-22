// Headless Chrome/Chromium driver over Chrome DevTools Protocol using Node built-ins only.

import { spawn, spawnSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { homedir, tmpdir } from "node:os";
import { delimiter, join } from "node:path";

export const VIEWPORTS = Object.freeze({
  desktop: Object.freeze({ name: "desktop", width: 1440, height: 900, mobile: false, scale: 1 }),
  narrow: Object.freeze({ name: "narrow", width: 1024, height: 768, mobile: false, scale: 1 }),
  tablet: Object.freeze({ name: "tablet", width: 720, height: 1024, mobile: true, scale: 2 }),
  mobile: Object.freeze({ name: "mobile", width: 390, height: 844, mobile: true, scale: 3 }),
});

const COMMAND_TIMEOUT_MS = 20_000;
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const KEYS = {
  Enter: { code: "Enter", keyCode: 13, text: "\r" }, Escape: { code: "Escape", keyCode: 27 },
  Tab: { code: "Tab", keyCode: 9 }, Backspace: { code: "Backspace", keyCode: 8 },
  ArrowRight: { code: "ArrowRight", keyCode: 39 }, ArrowLeft: { code: "ArrowLeft", keyCode: 37 },
};
const CHROME_ARGS = [
  "--headless=new", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check",
  "--disable-background-networking", "--disable-background-timer-throttling", "--disable-backgrounding-occluded-windows",
  "--disable-renderer-backgrounding", "--disable-component-update", "--disable-default-apps", "--disable-extensions",
  "--disable-sync", "--disable-features=Translate,MediaRouter,OptimizationHints", "--metrics-recording-only",
  "--mute-audio", "--password-store=basic", "--use-mock-keychain", "--hide-scrollbars", "--force-color-profile=srgb",
];

const onPath = (name) =>
  (process.env.PATH ?? "").split(delimiter).filter(Boolean).map((d) => join(d, name)).find((c) => existsSync(c)) ?? null;

function playwrightChromes() {
  const roots = [process.env.PLAYWRIGHT_BROWSERS_PATH, join(homedir(), "Library/Caches/ms-playwright"), join(homedir(), ".cache/ms-playwright")].filter(Boolean);
  const subpaths = [
    "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    "chrome-mac/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
    "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
    "chrome-linux64/chrome", "chrome-linux/chrome",
    "chrome-headless-shell-mac-arm64/chrome-headless-shell", "chrome-headless-shell-linux64/chrome-headless-shell",
  ];
  const found = [];
  for (const root of roots) {
    let entries;
    try { entries = readdirSync(root).filter((n) => /^chromium(_headless_shell)?-\d+$/.test(n)).sort().reverse(); } catch { continue; }
    for (const entry of entries) for (const sub of subpaths) found.push(join(root, entry, sub));
  }
  return found;
}

export function findChrome() {
  const env = process.env.CHROME_BIN?.trim();
  if (env) return existsSync(env) ? env : null;
  const candidates = [
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    join(homedir(), "Applications/Google Chrome.app/Contents/MacOS/Google Chrome"),
    ...["chromium", "chromium-browser", "google-chrome", "google-chrome-stable"].map(onPath),
    ...playwrightChromes(),
  ];
  for (const candidate of candidates) {
    if (candidate && existsSync(candidate) && spawnSync(candidate, ["--version"], { encoding: "utf8", timeout: 15_000 }).status === 0) return candidate;
  }
  return null;
}

async function waitForFile(path, timeoutMs, child) {
  const until = Date.now() + timeoutMs;
  while (Date.now() < until) {
    if (child.exitCode !== null) throw new Error(`the browser exited (${child.exitCode}) before it listened`);
    try {
      const [port, wsPath] = readFileSync(path, "utf8").split("\n");
      if (port && wsPath) return { port: Number(port), wsPath: wsPath.trim() };
    } catch { /* not written yet */ }
    await sleep(50);
  }
  throw new Error(`the browser wrote no ${path} in ${timeoutMs} ms`);
}

class Connection {
  constructor(socket) {
    this.socket = socket;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Set();
    socket.addEventListener("message", (event) => {
      const msg = JSON.parse(String(event.data));
      if (msg.id !== undefined) {
        const w = this.pending.get(msg.id);
        if (!w) return;
        this.pending.delete(msg.id);
        if (msg.error) w.reject(new Error(`${w.method}: ${msg.error.message}`));
        else w.resolve(msg.result ?? {});
        return;
      }
      for (const listener of this.listeners) listener(msg);
    });
    socket.addEventListener("close", () => {
      for (const w of this.pending.values()) w.reject(new Error(`${w.method}: connection closed`));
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
    const msg = sessionId ? { id, method, params, sessionId } : { id, method, params };
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => { if (this.pending.delete(id)) reject(new Error(`${method}: no answer in ${COMMAND_TIMEOUT_MS} ms`)); }, COMMAND_TIMEOUT_MS);
      const done = (fn) => (v) => { clearTimeout(timer); fn(v); };
      this.pending.set(id, { resolve: done(resolve), reject: done(reject), method });
      this.socket.send(JSON.stringify(msg));
    });
  }

  on(listener) { this.listeners.add(listener); return () => this.listeners.delete(listener); }
  close() { try { this.socket.close(); } catch { /* already closed */ } }
}

export async function launchBrowser({ binary = findChrome(), timeoutMs = 30_000 } = {}) {
  if (!binary) throw new Error("no Chrome or Chromium on this host");
  const profile = mkdtempSync(join(tmpdir(), "spawn-web-e2e-"));
  const args = [...CHROME_ARGS, `--user-data-dir=${profile}`, "about:blank"];
  if (process.platform === "linux" && (process.getuid?.() === 0 || process.env.CI === "true")) args.unshift("--no-sandbox");
  const child = spawn(binary, args, { stdio: ["ignore", "ignore", "pipe"] });
  let stderr = "";
  child.stderr.on("data", (chunk) => { stderr = (stderr + chunk).slice(-4_000); });
  let closed = false;
  const cleanup = () => {
    if (!closed) { closed = true; try { child.kill("SIGKILL"); } catch { /* gone */ } }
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
    binary, product, connection,
    async newPage(viewport = VIEWPORTS.desktop) {
      const { targetId } = await connection.send("Target.createTarget", { url: "about:blank" });
      const { sessionId } = await connection.send("Target.attachToTarget", { targetId, flatten: true });
      const page = new Page(connection, sessionId, targetId);
      await page.init(viewport);
      return page;
    },
    async close() {
      process.removeListener("exit", onExit);
      try { await Promise.race([connection.send("Browser.close"), sleep(2_000)]); } catch { /* closed */ }
      connection.close();
      await Promise.race([new Promise((resolve) => child.once("exit", resolve)), sleep(3_000)]);
      cleanup();
    },
  };
}

const describe = (target) => (typeof target === "string" ? target : JSON.stringify(target));
const FIND = `(target) => {
  const visible = (el) => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width > 0 && r.height > 0 && s.visibility !== "hidden" && s.display !== "none"; };
  if (typeof target === "string") return [...document.querySelectorAll(target)].find(visible) ?? null;
  if (target.label !== undefined) return [...document.querySelectorAll(target.selector ?? "*")].find((el) => el.getAttribute("aria-label") === target.label && visible(el)) ?? null;
  const want = target.text.replace(/\\s+/g, " ").trim();
  const sel = target.selector ?? "button, a, [role=tab], [role=radio], h1, h2, h3, p, span, li, div, label, kbd";
  const hits = [...document.querySelectorAll(sel)].filter((el) => {
    if (!visible(el)) return false;
    const text = (el.innerText ?? el.textContent ?? "").replace(/\\s+/g, " ").trim();
    return target.exact === false ? text.includes(want) : text === want;
  });
  hits.sort((a, b) => (a.innerText ?? "").length - (b.innerText ?? "").length);
  return hits[0] ?? null;
}`;

export class Page {
  constructor(connection, sessionId, targetId) {
    Object.assign(this, { connection, sessionId, targetId, errors: [], console: [], viewport: VIEWPORTS.desktop });
    this.unsubscribe = connection.on((msg) => {
      if (msg.sessionId !== this.sessionId) return;
      if (msg.method === "Runtime.exceptionThrown") {
        const d = msg.params.exceptionDetails;
        this.errors.push({ kind: "pageerror", text: d.exception?.description ?? d.text ?? "uncaught exception" });
      } else if (msg.method === "Runtime.consoleAPICalled") {
        const text = msg.params.args.map((a) => (a.value !== undefined ? String(a.value) : (a.description ?? a.type))).join(" ");
        this.console.push({ type: msg.params.type, text });
        if (msg.params.type === "error" || msg.params.type === "assert") this.errors.push({ kind: "console.error", text });
      } else if (msg.method === "Log.entryAdded") {
        const e = msg.params.entry;
        this.console.push({ type: `log:${e.level}`, text: `${e.text} ${e.url ?? ""}`.trim() });
        if (e.level === "error" && e.source !== "network") this.errors.push({ kind: `log:${e.source}`, text: e.text });
      }
    });
  }

  send(method, params = {}) { return this.connection.send(method, params, this.sessionId); }
  mouse(type, x, y, extra = {}) { return this.send("Input.dispatchMouseEvent", { type, x, y, ...extra }); }
  mouseTo(x, y) { return this.mouse("mouseMoved", x, y); }
  beforeLoad(source) { return this.send("Page.addScriptToEvaluateOnNewDocument", { source }); }
  type(text) { return this.send("Input.insertText", { text }); }
  touch(type, points = []) {
    return this.send("Input.dispatchTouchEvent", { type, touchPoints: points.map((p) => ({ ...p, radiusX: 4, radiusY: 4, force: 1, id: 1 })) });
  }

  async init(viewport) {
    for (const m of ["Page.enable", "Runtime.enable", "Log.enable", "Page.bringToFront"]) await this.send(m);
    await this.setViewport(viewport);
  }

  async setViewport(viewport) {
    this.viewport = viewport;
    await this.send("Emulation.setDeviceMetricsOverride", {
      width: viewport.width, height: viewport.height, deviceScaleFactor: viewport.scale,
      mobile: viewport.mobile, screenWidth: viewport.width, screenHeight: viewport.height,
    });
    await this.send("Emulation.setTouchEmulationEnabled", { enabled: viewport.mobile, maxTouchPoints: viewport.mobile ? 5 : 1 });
    const pointer = viewport.mobile ? "coarse" : "fine";
    await this.send("Emulation.setEmulatedMedia", {
      features: [
        { name: "pointer", value: pointer }, { name: "any-pointer", value: pointer },
        { name: "hover", value: viewport.mobile ? "none" : "hover" }, { name: "prefers-reduced-motion", value: "reduce" },
      ],
    });
  }

  async evaluate(fn, ...args) {
    const expression = typeof fn === "function" ? `(${fn})(...${JSON.stringify(args)})` : fn;
    const { result, exceptionDetails } = await this.send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true, userGesture: true });
    if (exceptionDetails) throw new Error(`evaluate failed: ${exceptionDetails.exception?.description ?? exceptionDetails.text}`);
    return result.value;
  }

  async goto(url) {
    const loaded = new Promise((resolve) => {
      const off = this.connection.on((m) => { if (m.sessionId === this.sessionId && m.method === "Page.loadEventFired") { off(); resolve(); } });
    });
    const { errorText } = await this.send("Page.navigate", { url });
    if (errorText) throw new Error(`navigate ${url}: ${errorText}`);
    await Promise.race([loaded, sleep(15_000)]);
  }

  async waitFor(fn, { timeout = 8_000, interval = 40, what = "condition" } = {}, ...args) {
    const until = Date.now() + timeout;
    for (let last; ; await sleep(interval)) {
      try {
        last = await this.evaluate(fn, ...args);
        if (last) return last;
      } catch (cause) { last = cause.message; }
      if (Date.now() > until) throw new Error(`timed out after ${timeout} ms waiting for ${what} (last: ${JSON.stringify(last)})`);
    }
  }

  waitForElement(target, options = {}) {
    return this.waitFor(`(${FIND})(${JSON.stringify(target)})?.getBoundingClientRect()?.toJSON() ?? null`, { what: describe(target), ...options });
  }
  waitForText(text, options = {}) {
    return this.waitFor((want) => (document.body?.innerText ?? "").replace(/\s+/g, " ").includes(want), { what: `text ${JSON.stringify(text)}`, ...options }, text);
  }
  rect(target) { return this.evaluate(`(${FIND})(${JSON.stringify(target)})?.getBoundingClientRect()?.toJSON() ?? null`); }
  async exists(target) { return (await this.rect(target)) !== null; }

  async click(target, options = {}) {
    await this.waitForElement(target, options);
    const box = await this.evaluate(
      `(() => { const el = (${FIND})(${JSON.stringify(target)}); el.scrollIntoView({ block: "nearest", inline: "nearest" }); return el.getBoundingClientRect().toJSON(); })()`,
    );
    const [x, y] = [box.x + box.width / 2, box.y + box.height / 2];
    if (this.viewport.mobile && options.mouse !== true) await this.tapAt(x, y);
    else await this.clickAt(x, y);
    return box;
  }

  async clickAt(x, y) {
    await this.mouse("mouseMoved", x, y);
    await this.mouse("mousePressed", x, y, { button: "left", buttons: 1, clickCount: 1 });
    await this.mouse("mouseReleased", x, y, { button: "left", buttons: 0, clickCount: 1 });
  }
  async tapAt(x, y) { await this.touch("touchStart", [{ x, y }]); await this.touch("touchEnd"); }

  async hover(target) {
    const box = await this.waitForElement(target);
    await this.mouse("mouseMoved", box.x + box.width / 2, box.y + box.height / 2);
    return box;
  }

  async drag(from, to, steps = 12) {
    const at = (i) => ({ x: from.x + ((to.x - from.x) * i) / steps, y: from.y + ((to.y - from.y) * i) / steps });
    if (this.viewport.mobile) {
      await this.touch("touchStart", [from]);
      for (let i = 1; i <= steps; i += 1) await this.touch("touchMove", [at(i)]);
      await sleep(80);
      return this.touch("touchEnd");
    }
    await this.mouse("mouseMoved", from.x, from.y);
    await this.mouse("mousePressed", from.x, from.y, { button: "left", buttons: 1, clickCount: 1 });
    for (let i = 1; i <= steps; i += 1) { const p = at(i); await this.mouse("mouseMoved", p.x, p.y, { button: "left", buttons: 1 }); }
    await this.mouse("mouseReleased", to.x, to.y, { button: "left", buttons: 0, clickCount: 1 });
  }

  async press(key) {
    const known = KEYS[key] ?? { code: key, keyCode: key.toUpperCase().charCodeAt(0) };
    const base = { key, code: known.code, windowsVirtualKeyCode: known.keyCode, nativeVirtualKeyCode: known.keyCode };
    await this.send("Input.dispatchKeyEvent", { type: known.text ? "keyDown" : "rawKeyDown", ...base, ...(known.text ? { text: known.text } : {}) });
    await this.send("Input.dispatchKeyEvent", { type: "keyUp", ...base });
    if (key === "Escape") await this.send("Page.bringToFront");
  }

  async screenshot(path) {
    const { data } = await this.send("Page.captureScreenshot", { format: "png", captureBeyondViewport: false });
    writeFileSync(path, Buffer.from(data, "base64"));
    return path;
  }

  async frames(count = 2) {
    await this.evaluate((n) => new Promise((r) => { const step = (left) => (left === 0 ? r(true) : requestAnimationFrame(() => step(left - 1))); step(n); }), count);
  }

  async close() {
    this.unsubscribe();
    try { await this.connection.send("Target.closeTarget", { targetId: this.targetId }); } catch { /* gone */ }
  }
}
