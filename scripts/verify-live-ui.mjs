#!/usr/bin/env node
// Zero-secret live API + Headless Chrome CDP smoke verifier for Spawn Web UI.
// Pure Node 22+ ESM built-ins only (zero external npm dependencies).

import { spawn } from "node:child_process";
import fs from "node:fs";
import net from "node:net";
import os from "node:os";
import path from "node:path";

const DEFAULT_URL = "https://spawn.chenllm.com";
const DEFAULT_TOKEN_ENV = "SPAWN_SERVE_TOKEN";
const TOKEN_STORAGE_KEY = "spawn.serve.token";
const BANNED_JARGON = [
  "ack 1124",
  "mutation",
  "code.claude.com/changelog",
  "Cogitated",
  "Sautéed",
];

const VIEWPORTS = [
  { name: "desktop", width: 1280, height: 800, mobile: false, deviceScaleFactor: 1 },
  { name: "tablet", width: 720, height: 1024, mobile: true, deviceScaleFactor: 2 },
  { name: "mobile", width: 390, height: 844, mobile: true, deviceScaleFactor: 2 },
];

function printHelp() {
  process.stdout.write(
    [
      "Usage: node scripts/verify-live-ui.mjs [options]",
      "",
      "Verify live Spawn API (/api/home, /api/agents) and headless Chrome CDP views",
      "(Desktop 1280x800, Tablet 720x1024 & Mobile 390x844 across all SPA routes + live terminal).",
      "",
      "Options:",
      `  --url <base>         Base URL (default: ${DEFAULT_URL})`,
      `  --token-env <VAR>    Env var holding bearer token (default: ${DEFAULT_TOKEN_ENV})`,
      "  --token-stdin        Read bearer token from stdin instead of env",
      "  --chrome <path>      Explicit Chrome/Chromium binary path (auto-detected if omitted)",
      "  --out-dir <dir>      Optional directory to save PNG screenshots",
      "  -h, --help           Show this help message and exit 0",
      "",
    ].join("\n"),
  );
}

function parseArgs(argv) {
  const opts = {
    url: DEFAULT_URL,
    tokenEnv: DEFAULT_TOKEN_ENV,
    tokenStdin: false,
    chrome: null,
    outDir: null,
    help: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "-h" || arg === "--help") {
      opts.help = true;
      return opts;
    }
    if (arg === "--token-stdin") {
      opts.tokenStdin = true;
      continue;
    }
    const next = () => {
      if (i + 1 >= argv.length || !argv[i + 1]) {
        throw new Error(`${arg} requires a non-empty value`);
      }
      i += 1;
      return argv[i];
    };
    if (arg === "--url") opts.url = next().replace(/\/+$/, "");
    else if (arg === "--token-env") opts.tokenEnv = next();
    else if (arg === "--chrome") opts.chrome = next();
    else if (arg === "--out-dir") opts.outDir = next();
    else throw new Error(`unknown argument: ${arg}`);
  }
  return opts;
}

async function readToken(opts) {
  if (opts.tokenStdin) {
    const chunks = [];
    for await (const chunk of process.stdin) chunks.push(chunk);
    const tok = Buffer.concat(chunks).toString("utf8").trim();
    if (!tok) throw new Error("empty bearer token on stdin");
    return tok;
  }
  const tok = (process.env[opts.tokenEnv] ?? "").trim();
  if (!tok) throw new Error(`bearer token env var ${opts.tokenEnv} is unset or empty`);
  return tok;
}

function redactUrl(raw) {
  try {
    const u = new URL(raw);
    return `${u.origin}${u.pathname}`;
  } catch {
    return String(raw).split(/[?#]/)[0];
  }
}

async function fetchJson(url, token) {
  const res = await fetch(url, {
    headers: { Authorization: `Bearer ${token}`, Accept: "application/json" },
    signal: AbortSignal.timeout(15_000),
  });
  const text = await res.text();
  let json = null;
  try {
    json = JSON.parse(text);
  } catch {
    return { status: res.status, ok: false, json: null, parseError: true };
  }
  return { status: res.status, ok: res.ok, json, parseError: false };
}

async function verifyApi(baseUrl, token) {
  const violations = [];
  const homeRes = await fetchJson(`${baseUrl}/api/home`, token);
  const agentsRes = await fetchJson(`${baseUrl}/api/agents`, token);

  const home = homeRes.json;
  const tone = home?.system_status?.tone ?? null;
  const reasons = Array.isArray(home?.system_status?.reasons) ? home.system_status.reasons : null;
  const alwaysOnRunning = home?.always_on?.running ?? 0;
  const alwaysOnExpected = home?.always_on?.expected ?? 1;
  const disk = home?.system_status?.host_resources?.disk ?? null;
  const diskLabel = disk?.label ?? null;
  const diskLow = disk?.low === true;

  if (homeRes.status !== 200 || !home || typeof home !== "object") {
    violations.push(`api/home returned HTTP ${homeRes.status} (invalid JSON=${homeRes.parseError})`);
  } else {
    if (tone !== "healthy") violations.push(`api/home system_status.tone=${String(tone)} (expected healthy)`);
    if (!reasons || reasons.length !== 0) {
      violations.push(`api/home system_status.reasons=${JSON.stringify(reasons)} (expected [])`);
    }
    if (alwaysOnRunning < alwaysOnExpected) {
      violations.push(`api/home always_on=${alwaysOnRunning}/${alwaysOnExpected}`);
    }
    if (diskLabel === "tmpdir" && !diskLow) {
      violations.push("api/home disk reported healthy tmpdir (misreport)");
    }
  }

  let liveTerminal = null;
  if (agentsRes.status !== 200 || !agentsRes.json || typeof agentsRes.json !== "object") {
    violations.push(`api/agents returned HTTP ${agentsRes.status} (invalid JSON=${agentsRes.parseError})`);
  } else {
    const list = Array.isArray(agentsRes.json)
      ? agentsRes.json
      : Array.isArray(agentsRes.json.agents)
        ? agentsRes.json.agents
        : [];
    const live = list.find(
      (a) =>
        a?.state?.state === "live" &&
        typeof a?.address === "string" &&
        a.address.includes("/") &&
        a?.labels?.["spawn.control"] !== "observe_only",
    ) ?? list.find(
      (a) => a?.state?.state === "live" && typeof a?.address === "string" && a.address.includes("/"),
    );
    liveTerminal = live?.address ?? null;
  }

  return {
    summary: {
      home_status: homeRes.status,
      tone,
      reasons: reasons ?? [],
      always_on: `${alwaysOnRunning}/${alwaysOnExpected}`,
      disk: diskLabel,
      disk_low: diskLow,
      agents_status: agentsRes.status,
      live_terminal: liveTerminal,
    },
    liveTerminal,
    violations,
  };
}

function findChrome(explicitPath) {
  if (explicitPath) {
    if (!fs.existsSync(explicitPath)) throw new Error(`Chrome binary not found: ${explicitPath}`);
    return explicitPath;
  }
  const candidates =
    process.platform === "darwin"
      ? [
          "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
          "/Applications/Chromium.app/Contents/MacOS/Chromium",
          "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser",
        ]
      : [
          "/usr/bin/google-chrome",
          "/usr/bin/google-chrome-stable",
          "/usr/bin/chromium",
          "/usr/bin/chromium-browser",
          "/snap/bin/chromium",
        ];
  for (const p of candidates) {
    if (fs.existsSync(p)) return p;
  }
  const pathDirs = (process.env.PATH ?? "").split(path.delimiter).filter(Boolean);
  for (const bin of ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"]) {
    for (const dir of pathDirs) {
      const full = path.join(dir, bin);
      if (fs.existsSync(full)) return full;
    }
  }
  throw new Error("could not auto-detect Chrome/Chromium; pass --chrome <path>");
}

function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on("error", reject);
    srv.listen(0, "127.0.0.1", () => {
      const addr = srv.address();
      const port = typeof addr === "object" && addr ? addr.port : 0;
      srv.close(() => resolve(port));
    });
  });
}

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function waitForPageTarget(port, timeoutMs = 15_000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/list`, {
        signal: AbortSignal.timeout(2_000),
      });
      if (res.ok) {
        const list = await res.json();
        const page = list.find((t) => t.type === "page" && t.webSocketDebuggerUrl);
        if (page) return page.webSocketDebuggerUrl;
      }
    } catch {
      /* Chrome still starting */
    }
    await sleep(150);
  }
  throw new Error("timed out waiting for Chrome DevTools target");
}

class CdpClient {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    ws.addEventListener("message", (ev) => {
      const msg = JSON.parse(String(ev.data));
      if (msg.id !== undefined) {
        const entry = this.pending.get(msg.id);
        if (!entry) return;
        this.pending.delete(msg.id);
        clearTimeout(entry.timer);
        if (msg.error) entry.reject(new Error(`CDP ${entry.method}: ${msg.error.message}`));
        else entry.resolve(msg.result);
      } else if (msg.method) {
        const fns = this.listeners.get(msg.method);
        if (fns) for (const fn of fns) fn(msg.params);
      }
    });
  }

  static async connect(wsUrl) {
    const ws = new WebSocket(wsUrl);
    await new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error("CDP WebSocket connect timeout")), 10_000);
      ws.addEventListener("open", () => {
        clearTimeout(timer);
        resolve();
      });
      ws.addEventListener("error", () => {
        clearTimeout(timer);
        reject(new Error("CDP WebSocket connection failed"));
      });
    });
    return new CdpClient(ws);
  }

  on(method, fn) {
    if (!this.listeners.has(method)) this.listeners.set(method, new Set());
    this.listeners.get(method).add(fn);
    return () => this.listeners.get(method)?.delete(fn);
  }

  send(method, params = {}, timeoutMs = 15_000) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`CDP ${method} timed out after ${timeoutMs}ms`));
      }, timeoutMs);
      this.pending.set(id, { method, resolve, reject, timer });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }

  close() {
    for (const entry of this.pending.values()) clearTimeout(entry.timer);
    this.pending.clear();
    try {
      this.ws.close();
    } catch {
      /* ignore */
    }
  }
}

async function evalJson(cdp, expression) {
  const res = await cdp.send("Runtime.evaluate", {
    expression,
    returnByValue: true,
    awaitPromise: true,
  });
  if (res.exceptionDetails) {
    throw new Error(res.exceptionDetails.text ?? "Runtime.evaluate exception");
  }
  return res.result?.value;
}

async function auditView(cdp, baseUrl, viewport, route, outDir) {
  const consoleErrors = [];
  const pageErrors = [];
  const httpErrors = [];
  const archiveReqIds = new Set();
  const archiveAborts = [];

  const offConsole = cdp.on("Runtime.consoleAPICalled", (p) => {
    if (p.type !== "error") return;
    const text = (p.args ?? []).map((a) => a.value ?? a.description ?? a.type).join(" ");
    consoleErrors.push(text.slice(0, 200));
  });
  const offException = cdp.on("Runtime.exceptionThrown", (p) => {
    const desc = p.exceptionDetails?.exception?.description ?? p.exceptionDetails?.text ?? "uncaught exception";
    pageErrors.push(String(desc).slice(0, 200));
  });
  const offRequest = cdp.on("Network.requestWillBeSent", (p) => {
    if (route.verifyArchive && String(p.request?.url ?? "").includes("/api/raw-sessions")) archiveReqIds.add(p.requestId);
  });
  const offFailed = cdp.on("Network.loadingFailed", (p) => {
    if (route.verifyArchive && archiveReqIds.has(p.requestId) && (p.canceled || /ABORTED/i.test(p.errorText ?? ""))) archiveAborts.push(p.errorText || "canceled");
  });
  const offResponse = cdp.on("Network.responseReceived", (p) => {
    if ((p.response?.status ?? 0) >= 400) {
      httpErrors.push(`${p.response.status} ${redactUrl(p.response.url)}`);
    }
  });

  try {
    await cdp.send("Emulation.setDeviceMetricsOverride", {
      width: viewport.width,
      height: viewport.height,
      deviceScaleFactor: viewport.deviceScaleFactor,
      mobile: viewport.mobile,
    });
    await cdp.send("Page.navigate", { url: "about:blank" });
    await sleep(150);
    consoleErrors.length = 0;
    pageErrors.length = 0;
    httpErrors.length = 0;
    archiveReqIds.clear();
    archiveAborts.length = 0;

    let loadResolved = false;
    let resolveLoad = () => {};
    const loadDone = new Promise((r) => {
      resolveLoad = () => {
        if (!loadResolved) {
          loadResolved = true;
          r();
        }
      };
    });
    const offLoad = cdp.on("Page.loadEventFired", resolveLoad);
    const targetUrl = `${baseUrl}${route.path}`;
    await cdp.send("Page.navigate", { url: targetUrl });
    await Promise.race([loadDone, sleep(10_000)]);
    offLoad();

    // Wait for route readiness (SPA hydration + async API data / xterm mount).
    const deadline = Date.now() + (route.expectXterm || route.verifyArchive ? 10_000 : 8_000);
    let readyMatched = false;
    while (Date.now() < deadline) {
      const ready = await evalJson(
        cdp,
        `(() => {
          if (${JSON.stringify(route.expectXterm)}) {
            const el = document.querySelector(".xterm");
            if (!el) return false;
            const r = el.getBoundingClientRect();
            return r.width > 0 && r.height > 0;
          }
          if (${JSON.stringify(Boolean(route.verifyArchive))}) {
            return Boolean(document.querySelector("main aside button")) || (document.body?.innerText ?? "").includes("暂无匹配的原始会话");
          }
          if (${JSON.stringify(route.readySelector)}) {
            return Boolean(document.querySelector(${JSON.stringify(route.readySelector)}));
          }
          return document.querySelector("main") !== null && !document.querySelector("main [aria-busy=true]") && (document.body?.innerText?.trim().length ?? 0) > 20;
        })()`,
      );
      if (ready) {
        readyMatched = true;
        break;
      }
      await sleep(250);
    }
    let archiveRendered = !route.verifyArchive;
    if (route.verifyArchive && readyMatched) {
      const hasSession = await evalJson(cdp, `(() => { const b = document.querySelector("main aside button"); if (b) b.click(); return Boolean(b); })()`);
      if (!hasSession) archiveRendered = true;
      else {
        for (const end = Date.now() + 10_000; Date.now() < end && !archiveRendered; ) {
          archiveRendered = await evalJson(cdp, `Boolean(document.querySelector("main section article, main section pre"))`);
          if (!archiveRendered) await sleep(250);
        }
      }
    }
    await sleep(500);

    const dom = await evalJson(
      cdp,
      `(() => {
        const text = document.body?.innerText ?? "";
        const miniMonitorCount = document.querySelectorAll(
          '[data-testid*="MiniMonitor"], [class*="MiniMonitor"], [data-mini-monitor]'
        ).length + (/MiniMonitor/.test(text) ? 1 : 0);
        const banned = ${JSON.stringify(BANNED_JARGON)}.filter((needle) => text.includes(needle));
        const scrollWidth = document.documentElement.scrollWidth;
        const innerWidth = window.innerWidth;
        const main = document.querySelector("main") ?? document.body;
        const innerOverflows = [];
        for (const el of [main, ...main.querySelectorAll("*")]) {
          if (el.closest(".overflow-x-auto, .xterm, .agent-observe-host, [data-xterm-host], [data-mindmap-root], [data-spine-scroll-shell], [data-allow-x-scroll], svg")) continue;
          const st = getComputedStyle(el);
          const scrolls = st.overflowX === "auto" || st.overflowX === "scroll" || st.overflowY === "auto" || st.overflowY === "scroll";
          if (!scrolls || el.clientWidth < 120) continue;
          if (el.scrollWidth > el.clientWidth + 2) {
            innerOverflows.push(el.tagName.toLowerCase() + ":" + el.scrollWidth + ">" + el.clientWidth);
          }
        }
        const cardEscapes = [];
        for (const card of main.querySelectorAll(".rounded-card")) {
          if (card.closest(".overflow-x-auto, [data-mindmap-root], [data-spine-scroll-shell]")) continue;
          const cr = card.getBoundingClientRect();
          if (cr.width < 120 || cr.height < 20) continue;
          for (const child of card.querySelectorAll("table, aside, section, dl")) {
            if (child.closest(".overflow-x-auto")) continue;
            const r = child.getBoundingClientRect();
            if (r.width > 0 && r.right > cr.right + 2) {
              cardEscapes.push(child.tagName.toLowerCase() + ":" + Math.round(r.right) + ">" + Math.round(cr.right));
            }
          }
        }
        const xtermEl = document.querySelector(".xterm");
        const xtermRect = xtermEl ? xtermEl.getBoundingClientRect() : null;
        const archiveAbortText = /AbortError|signal is aborted/i.test(text);
        return {
          miniMonitorCount,
          banned,
          scrollWidth,
          innerWidth,
          innerOverflows: innerOverflows.slice(0, 5),
          cardEscapes: cardEscapes.slice(0, 5),
          archiveAbortText,
          xterm: xtermRect ? { width: Math.round(xtermRect.width), height: Math.round(xtermRect.height) } : null,
        };
      })()`,
    );

    if (outDir) {
      fs.mkdirSync(outDir, { recursive: true });
      const shot = await cdp.send("Page.captureScreenshot", { format: "png" });
      const file = path.join(outDir, `${viewport.name}-${route.id}.png`);
      fs.writeFileSync(file, Buffer.from(shot.data, "base64"));
    }

    const violations = [];
    const tag = `${viewport.name}:${route.id}`;
    if (!readyMatched) {
      violations.push(`${tag} timed out waiting for ${route.readySelector ?? "route render"}`);
    }
    if (consoleErrors.length > 0) violations.push(`${tag} console.error: ${consoleErrors.join(" | ")}`);
    if (pageErrors.length > 0) violations.push(`${tag} pageerror: ${pageErrors.join(" | ")}`);
    if (httpErrors.length > 0) violations.push(`${tag} HTTP>=400: ${httpErrors.join(" | ")}`);
    if (dom.miniMonitorCount > 0) violations.push(`${tag} MiniMonitor detected (${dom.miniMonitorCount})`);
    if (dom.banned.length > 0) violations.push(`${tag} banned jargon visible: ${dom.banned.join(", ")}`);
    if (dom.scrollWidth > dom.innerWidth + 1) {
      violations.push(`${tag} horizontal overflow: scrollWidth=${dom.scrollWidth} > innerWidth=${dom.innerWidth}`);
    }
    if (dom.innerOverflows.length > 0) {
      violations.push(`${tag} inner horizontal overflow: ${dom.innerOverflows.join(", ")}`);
    }
    if (dom.cardEscapes.length > 0) {
      violations.push(`${tag} card boundary escape: ${dom.cardEscapes.join(", ")}`);
    }
    if (route.verifyArchive && !archiveRendered) violations.push(`${tag} raw archive first session failed to render conversation card`);
    if (route.verifyArchive && (archiveAborts.length > 0 || dom.archiveAbortText)) {
      violations.push(`${tag} raw archive abort detected (network=${archiveAborts.length}, text=${dom.archiveAbortText})`);
    }
    if (route.expectXterm && (!dom.xterm || dom.xterm.width <= 0 || dom.xterm.height <= 0)) {
      violations.push(`${tag} .xterm missing or zero-sized (${JSON.stringify(dom.xterm)})`);
    }

    return {
      view: tag,
      ok: violations.length === 0,
      console_errors: consoleErrors.length,
      page_errors: pageErrors.length,
      http_errors: httpErrors.length,
      scroll_width: dom.scrollWidth,
      inner_width: dom.innerWidth,
      ...(route.expectXterm ? { xterm: dom.xterm } : {}),
      violations,
    };
  } finally {
    offConsole();
    offException();
    offRequest();
    offFailed();
    offResponse();
  }
}

async function runBrowserAudit(opts, token, liveTerminal) {
  const chromeBin = findChrome(opts.chrome);
  const port = await getFreePort();
  const profileDir = fs.mkdtempSync(path.join(os.tmpdir(), "spawn-verify-live-ui-"));
  let child = null;
  let cdp = null;

  const routes = [
    { id: "home", path: "/#/fleet", readySelector: '[data-testid="system-tone"]', expectXterm: false },
    { id: "inbox", path: "/#/inbox", readySelector: null, expectXterm: false },
    { id: "graft", path: "/#/graft", readySelector: null, expectXterm: false },
    { id: "missions", path: "/#/missions", readySelector: null, expectXterm: false },
    { id: "features", path: "/#/features", readySelector: null, expectXterm: false },
    { id: "coverage", path: "/#/features/coverage", readySelector: null, expectXterm: false },
    { id: "agents", path: "/#/agents", readySelector: '[data-testid="swarm-overview"]', expectXterm: false },
    { id: "sessions", path: "/#/sessions", readySelector: null, expectXterm: false },
    { id: "sessions-archive", path: "/#/sessions?tab=archive", readySelector: null, expectXterm: false, verifyArchive: true },
    { id: "automation", path: "/#/automation", readySelector: '[data-testid="automation-runtime-scope"]', expectXterm: false },
    { id: "settings", path: "/#/settings", readySelector: null, expectXterm: false },
    { id: "policies", path: "/#/settings/policies", readySelector: null, expectXterm: false },
    { id: "cost", path: "/#/cost", readySelector: null, expectXterm: false },
    { id: "hardware", path: "/#/hardware", readySelector: null, expectXterm: false },
    { id: "grading", path: "/#/grading", readySelector: null, expectXterm: false },
    { id: "scorecard", path: "/#/scorecard", readySelector: null, expectXterm: false },
    { id: "show", path: "/#/show", readySelector: null, expectXterm: false },
  ];
  if (liveTerminal) {
    const encoded = liveTerminal.split("/").map(encodeURIComponent).join("/");
    routes.push({
      id: "terminal",
      path: `/#/agents?terminal=${encoded}`,
      readySelector: ".xterm",
      expectXterm: true,
    });
  }

  try {
    child = spawn(
      chromeBin,
      [
        "--headless=new",
        "--no-sandbox",
        "--disable-gpu",
        "--disable-dev-shm-usage",
        `--remote-debugging-port=${port}`,
        "--remote-debugging-address=127.0.0.1",
        `--user-data-dir=${profileDir}`,
        "--no-first-run",
        "--no-default-browser-check",
        "about:blank",
      ],
      { stdio: "ignore" },
    );

    const wsUrl = await waitForPageTarget(port);
    cdp = await CdpClient.connect(wsUrl);
    await cdp.send("Page.enable");
    await cdp.send("Runtime.enable");
    await cdp.send("Network.enable");
    await cdp.send("Page.addScriptToEvaluateOnNewDocument", {
      source: `try { window.localStorage.setItem(${JSON.stringify(TOKEN_STORAGE_KEY)}, ${JSON.stringify(token)}); } catch {}`,
    });

    const views = [];
    const violations = [];
    for (const viewport of VIEWPORTS) {
      for (const route of routes) {
        const res = await auditView(cdp, opts.url, viewport, route, opts.outDir);
        views.push(res);
        violations.push(...res.violations);
      }
    }
    return { views, violations };
  } finally {
    if (cdp) cdp.close();
    if (child && child.exitCode === null) {
      child.kill("SIGTERM");
      await Promise.race([
        new Promise((r) => child.once("exit", r)),
        sleep(2_000).then(() => {
          if (child.exitCode === null) child.kill("SIGKILL");
        }),
      ]);
    }
    fs.rmSync(profileDir, { recursive: true, force: true });
  }
}

async function main() {
  let opts;
  try {
    opts = parseArgs(process.argv.slice(2));
  } catch (err) {
    process.stderr.write(`verify-live-ui: ${err.message}\n`);
    process.exit(2);
  }
  if (opts.help) {
    printHelp();
    process.exit(0);
  }

  const token = await readToken(opts);
  const api = await verifyApi(opts.url, token);
  const browser = await runBrowserAudit(opts, token, api.liveTerminal);
  const violations = [...api.violations, ...browser.violations];
  const summary = {
    ok: violations.length === 0,
    url: opts.url,
    api: api.summary,
    views: browser.views.map(({ violations: _v, ...rest }) => rest),
    violations,
  };
  process.stdout.write(`${JSON.stringify(summary, null, 2)}\n`);
  process.exit(summary.ok ? 0 : 1);
}

main().catch((err) => {
  process.stderr.write(`verify-live-ui: ${err?.message ?? String(err)}\n`);
  process.exit(1);
});
