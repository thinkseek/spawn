#!/usr/bin/env node
// Cross-project Web & UI Evaluation Runner (Anti-Inflation Ratchet v2).
// Pure Node 22+ built-ins + raw CDP WebSocket; zero npm dependencies.

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

const EVALUATOR_VERSION = "ui-eval-v2-ratchet";
const ALL_PROJECTS = ["spawn", "pa", "creator", "graft", "chenllm.com"];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900, mobile: false, scale: 1 },
  { name: "mobile", width: 390, height: 844, mobile: true, scale: 2 },
  { name: "foldable", width: 712, height: 1024, mobile: true, scale: 2, routesOnly: ["fleet", "inbox", "graft", "features", "missions", "agents", "hardware", "cost", "grading", "scorecard", "sessions", "automation", "settings", "show"] },
  { name: "tablet", width: 768, height: 1024, mobile: true, scale: 2, routesOnly: ["fleet", "features"] },
];
const CHROME_ARGS = [
  "--headless=new", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check",
  "--disable-background-networking", "--disable-background-timer-throttling", "--disable-gpu",
  "--disable-dev-shm-usage", "--disable-default-apps", "--disable-extensions", "--mute-audio",
  "--hide-scrollbars", "--force-color-profile=srgb",
];
const COOKIE_ATTRS = new Set(["path", "domain", "expires", "max-age", "secure", "httponly", "samesite", "priority", "partitioned"]);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const redactUrl = (raw) => { try { const u = new URL(raw); return `${u.origin}${u.pathname}`; } catch { return String(raw).split(/[?#]/)[0]; } };
const clamp = (n, lo, hi) => Math.max(lo, Math.min(hi, Math.round(Number(n) || 0)));
export const safeSlug = (s) => {
  const cleaned = String(s ?? "").replace(/[^a-zA-Z0-9._-]+/g, "_").replace(/\.{2,}/g, "_").replace(/^[._]+|[._]+$/g, "");
  return cleaned || "_";
};
const dynamicSecrets = new Set(
  [process.env.SPAWN_EVAL_TOKEN, process.env.SPAWN_SERVE_TOKEN, process.env.PA_EVAL_TOKEN, process.env.GRAFT_EVAL_TOKEN, process.env.SPAWN_UI_EVAL_TOKEN]
    .map((v) => v?.trim()).filter((v) => v && v.length >= 4),
);
const registerSecret = (v) => { const s = String(v ?? "").trim(); if (s.length >= 4) dynamicSecrets.add(s); };
const scrubSecrets = (s) => { let out = String(s ?? ""); for (const tok of dynamicSecrets) out = out.split(tok).join("[REDACTED]"); return out; };
const HELP = `Usage: node scripts/ui-eval.mjs [options]
  --projects <list>     Comma-separated projects (default: ${ALL_PROJECTS.join(",")})
  --out <path.json>     Write exact UiEvalSnapshot JSON to file
  --details <path.json> Write full per-view L1/L2/X-Ray JSON to file
  --l15 <path.json>     Overlay commit-pinned cross-family L1.5 axes/evidence JSON
  --screenshots <dir>   Save viewport PNG screenshots (<project>__<view>.png)
  --xray                Emit per-view DOM scene-graph JSON (--screenshots and/or --details)
  --l2                  Run interactive route/theme/input chaos drills
  --include-linux       Probe LINUX_EVAL_URL alongside chenllm.com
  --push <base_url>     POST UiEvalSnapshot to <base_url>/api/grading/ui-eval
  -h, --help            Show this help and exit 0
Env: SPAWN_EVAL_URL, SPAWN_EVAL_TOKEN|SPAWN_SERVE_TOKEN, SPAWN_EVAL_COOKIE_FILE (spawn only),
  PA_EVAL_URL, PA_EVAL_TOKEN, CREATOR_EVAL_URL, GRAFT_EVAL_URL, GRAFT_EVAL_TOKEN,
  CHENLLM_EVAL_URL, CHENLLM_INCLUDE_LINUX, LINUX_EVAL_URL, UI_EVAL_COMMIT_MAP,
  CHROMIUM_BIN|CHROME_PATH, SPAWN_UI_EVAL_TOKEN|SPAWN_UI_EVAL_TOKEN_FILE|SPAWN_GRAFT_MONITOR_TOKEN_FILE.
`;

export function parseArgs(argv) {
  const opts = { projects: [...ALL_PROJECTS], out: null, details: null, l15: null, push: null, screenshots: null, xray: false, l2: false, includeLinux: process.env.CHENLLM_INCLUDE_LINUX === "1", help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "-h" || a === "--help") return { ...opts, help: true };
    if (a === "--xray") { opts.xray = true; continue; }
    if (a === "--l2") { opts.l2 = true; continue; }
    if (a === "--include-linux") { opts.includeLinux = true; continue; }
    const next = () => { if (!argv[i + 1]) throw new Error(`${a} requires a value`); return argv[++i]; };
    if (a === "--projects") opts.projects = next().split(",").map((s) => s.trim()).filter(Boolean);
    else if (a === "--out") opts.out = next();
    else if (a === "--details") opts.details = next();
    else if (a === "--l15") opts.l15 = next();
    else if (a === "--screenshots") opts.screenshots = next();
    else if (a === "--push") opts.push = next().replace(/\/+$/, "");
    else throw new Error(`unknown argument: ${a}`);
  }
  if (!opts.projects.length) throw new Error("--projects must not be empty");
  for (const p of opts.projects) if (!ALL_PROJECTS.includes(p)) throw new Error(`unknown project: ${p}`);
  return opts;
}

function findChrome() {
  const dirs = (process.env.PATH ?? "").split(path.delimiter).filter(Boolean);
  const onPath = ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser"].flatMap((b) => dirs.map((d) => path.join(d, b)));
  const found = [
    process.env.CHROMIUM_BIN, process.env.CHROME_PATH, process.env.CHROME_BIN,
    "/home/tiger/.local/bin/chromium", path.join(os.homedir(), ".local/bin/chromium"),
    ...onPath, "/usr/bin/google-chrome", "/usr/bin/chromium", "/usr/bin/chromium-browser",
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
  ].map((v) => v?.trim()).find((c) => c && fs.existsSync(c));
  if (!found) throw new Error("no Chromium/Chrome binary found; set CHROMIUM_BIN or CHROME_PATH");
  return found;
}

function resolvePushToken() {
  const readFile = (p) => (p?.trim() && fs.existsSync(p.trim()) ? fs.readFileSync(p.trim(), "utf8").trim() : "");
  const tok = process.env.SPAWN_UI_EVAL_TOKEN?.trim() || readFile(process.env.SPAWN_UI_EVAL_TOKEN_FILE) || readFile(process.env.SPAWN_GRAFT_MONITOR_TOKEN_FILE) || null;
  if (tok) registerSecret(tok);
  return tok;
}

const domainMatchesHost = (cookieDomain, host) => {
  const d = String(cookieDomain || "").trim().toLowerCase().replace(/^\./, ""), h = host.toLowerCase();
  return Boolean(d) && (h === d || h.endsWith(`.${d}`));
};

export function loadEvalCookies(project, targetUrl, cookieFile = process.env.SPAWN_EVAL_COOKIE_FILE) {
  if (project !== "spawn") return [];
  const file = cookieFile?.trim();
  if (!file) return [];
  if (!fs.existsSync(file)) throw new Error(`SPAWN_EVAL_COOKIE_FILE not found: ${file}`);
  let raw;
  try { raw = fs.readFileSync(file, "utf8").trim(); } catch (e) { throw new Error(`cannot read SPAWN_EVAL_COOKIE_FILE: ${e.message}`); }
  if (!raw) return [];
  let url;
  try { url = new URL(targetUrl); } catch { throw new Error(`invalid target URL for cookies: ${redactUrl(targetUrl)}`); }
  const host = url.hostname, secure = url.protocol === "https:";
  if (raw.startsWith("[") || raw.startsWith("{")) {
    let parsed;
    try { parsed = JSON.parse(raw); } catch { throw new Error("invalid JSON in SPAWN_EVAL_COOKIE_FILE"); }
    if (!Array.isArray(parsed)) throw new Error("SPAWN_EVAL_COOKIE_FILE JSON must be an array");
    const out = [];
    for (const c of parsed) {
      if (!c || typeof c.name !== "string" || !c.name.trim() || typeof c.value !== "string") continue;
      const dom = typeof c.domain === "string" && c.domain.trim() ? c.domain.trim() : host;
      if (!domainMatchesHost(dom, host)) continue;
      registerSecret(c.value);
      out.push({ name: c.name.trim(), value: c.value, domain: host, path: c.path || "/", secure: c.secure ?? secure, httpOnly: Boolean(c.httpOnly) });
    }
    return out;
  }
  return raw.split(";").map((pair) => pair.trim()).filter(Boolean).flatMap((pair) => {
    const eq = pair.indexOf("=");
    if (eq <= 0) return [];
    const name = pair.slice(0, eq).trim(), value = pair.slice(eq + 1).trim();
    if (!name || COOKIE_ATTRS.has(name.toLowerCase())) return [];
    registerSecret(value);
    return [{ name, value, domain: host, path: "/", secure }];
  });
}

class CdpConn {
  constructor(ws) {
    Object.assign(this, { ws, nextId: 1, pending: new Map(), listeners: new Set() });
    ws.addEventListener("message", (ev) => {
      const m = JSON.parse(String(ev.data));
      if (m.id === undefined) { for (const fn of this.listeners) fn(m); return; }
      const p = this.pending.get(m.id);
      if (!p) return;
      this.pending.delete(m.id); clearTimeout(p.t);
      if (m.error) p.rej(new Error(`${p.m}: ${m.error.message}`)); else p.res(m.result ?? {});
    });
    ws.addEventListener("close", () => { for (const p of this.pending.values()) { clearTimeout(p.t); p.rej(new Error(`${p.m}: closed`)); } this.pending.clear(); });
  }
  static async open(url) {
    const ws = new WebSocket(url);
    await new Promise((res, rej) => {
      const t = setTimeout(() => rej(new Error("CDP connect timeout")), 10_000);
      ws.addEventListener("open", () => { clearTimeout(t); res(); }, { once: true });
      ws.addEventListener("error", () => { clearTimeout(t); rej(new Error("CDP connect failed")); }, { once: true });
    });
    return new CdpConn(ws);
  }
  send(method, params = {}, sessionId = undefined) {
    const id = this.nextId++;
    return new Promise((res, rej) => {
      const t = setTimeout(() => { if (this.pending.delete(id)) rej(new Error(`${method}: timeout`)); }, 20_000);
      this.pending.set(id, { res, rej, t, m: method });
      this.ws.send(JSON.stringify(sessionId ? { id, method, params, sessionId } : { id, method, params }));
    });
  }
  on(fn) { this.listeners.add(fn); return () => this.listeners.delete(fn); }
  close() { try { this.ws.close(); } catch { /* closed */ } }
}

async function launchBrowser() {
  const runTmp = fs.mkdtempSync(path.join(os.tmpdir(), "spawn-ui-eval-"));
  const profile = path.join(runTmp, "profile");
  fs.mkdirSync(profile, { mode: 0o700 });
  const detached = process.platform !== "win32";
  const args = [...(process.platform === "linux" ? ["--no-sandbox"] : []), ...CHROME_ARGS, `--user-data-dir=${profile}`, "about:blank"];
  const child = spawn(findChrome(), args, { stdio: ["ignore", "ignore", "pipe"], detached, env: { ...process.env, TMPDIR: runTmp, TEMP: runTmp, TMP: runTmp } });
  let stderr = ""; child.stderr.on("data", (d) => { stderr = (stderr + d).slice(-2000); });
  const signalGroup = (sig) => { if (!child.pid) return; try { process.kill(detached ? -child.pid : child.pid, sig); } catch { /* gone */ } try { child.kill(sig); } catch { /* gone */ } };
  const groupAlive = () => { if (!child.pid || !detached) return child.exitCode === null; try { process.kill(-child.pid, 0); return true; } catch (e) { return e?.code === "EPERM"; } };
  const killAndRemove = async () => {
    const exited = child.exitCode !== null ? Promise.resolve() : new Promise((r) => child.once("exit", r));
    signalGroup("SIGTERM");
    await Promise.race([exited, sleep(1500)]);
    if (groupAlive()) {
      signalGroup("SIGKILL");
      const deadline = Date.now() + 3000;
      while (groupAlive() && Date.now() < deadline) await sleep(50);
    }
    let lastErr = null;
    for (let i = 0; i < 20; i += 1) {
      try { fs.rmSync(runTmp, { recursive: true, force: true }); if (!fs.existsSync(runTmp)) return; } catch (e) { lastErr = e; }
      await sleep(150);
    }
    throw new Error(`failed to remove temp browser dir ${runTmp}: ${lastErr?.message ?? "still exists"}`);
  };
  let conn;
  try {
    const portFile = path.join(profile, "DevToolsActivePort"), until = Date.now() + 20_000;
    let info = null;
    while (Date.now() < until && !info) {
      if (child.exitCode !== null) throw new Error(`browser exited (${child.exitCode}): ${scrubSecrets(stderr)}`);
      try { const [p, ws] = fs.readFileSync(portFile, "utf8").split("\n"); if (p && ws) info = { port: Number(p), ws: ws.trim() }; } catch { /* wait */ }
      if (!info) await sleep(60);
    }
    if (!info) throw new Error(`no DevToolsActivePort: ${scrubSecrets(stderr)}`);
    conn = await CdpConn.open(`ws://127.0.0.1:${info.port}${info.ws}`);
  } catch (e) {
    try { conn?.close(); } catch { /* closed */ }
    await killAndRemove().catch((ce) => { process.stderr.write(`ui-eval: ${ce.message}\n`); });
    throw e;
  }
  return {
    async newPage(vp, initJs = "", cookies = [], project = "") {
      const { browserContextId } = await conn.send("Target.createBrowserContext", { disposeOnDetach: true });
      const { targetId } = await conn.send("Target.createTarget", { url: "about:blank", browserContextId });
      const { sessionId } = await conn.send("Target.attachToTarget", { targetId, flatten: true });
      const send = (m, p = {}) => conn.send(m, p, sessionId), errors = [], httpErrors = [];
      let currentDoc = "";
      const docKey = (u) => { try { const p = new URL(u); return `${p.origin}${p.pathname}${p.search}`; } catch { return String(u).split("#")[0]; } };
      const off = conn.on((msg) => {
        if (msg.sessionId !== sessionId) return;
        if (msg.method === "Runtime.exceptionThrown") errors.push(scrubSecrets(msg.params.exceptionDetails?.exception?.description ?? msg.params.exceptionDetails?.text ?? "pageerror"));
        else if (msg.method === "Runtime.consoleAPICalled" && (msg.params.type === "error" || msg.params.type === "assert")) errors.push(scrubSecrets((msg.params.args ?? []).map((a) => a.value ?? a.description ?? a.type).join(" ")).slice(0, 160));
        else if (msg.method === "Network.responseReceived" && (msg.params.response?.status ?? 0) >= 400) httpErrors.push(scrubSecrets(`${msg.params.response.status} ${redactUrl(msg.params.response.url)}`));
      });
      for (const m of ["Page.enable", "Runtime.enable", "Network.enable"]) await send(m);
      for (const c of cookies) {
        const res = await send("Network.setCookie", c);
        if (res?.success === false) throw new Error(`Network.setCookie rejected cookie ${c.name}`);
      }
      const clsInit = `window.__uiEvalCls=0;window.__uiEvalClsBase=0;try{new PerformanceObserver(l=>{for(const e of l.getEntries())if(!e.hadRecentInput)window.__uiEvalCls+=e.value||0;}).observe({type:"layout-shift",buffered:true});}catch{}`;
      await send("Page.addScriptToEvaluateOnNewDocument", { source: `${clsInit}\n${initJs}` });
      await send("Emulation.setDeviceMetricsOverride", { width: vp.width, height: vp.height, deviceScaleFactor: vp.scale, mobile: vp.mobile, screenWidth: vp.width, screenHeight: vp.height });
      await send("Emulation.setTouchEmulationEnabled", { enabled: vp.mobile, maxTouchPoints: vp.mobile ? 5 : 1 });
      const evalJs = async (fn, ...a) => {
        const r = await send("Runtime.evaluate", { expression: typeof fn === "function" ? `(${fn})(...${JSON.stringify(a)})` : fn, awaitPromise: true, returnByValue: true });
        if (r.exceptionDetails) throw new Error(scrubSecrets(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text ?? "eval error"));
        return r.result?.value;
      };
      return {
        errors, httpErrors, evalJs, send,
        clearErrors() { errors.length = 0; httpErrors.length = 0; },
        async goto(url, waitMs = 1200) {
          errors.length = 0; httpErrors.length = 0;
          const nextDoc = docKey(url);
          if (currentDoc && nextDoc === currentDoc && url.includes("#")) {
            await evalJs(() => {
              window.__uiEvalCls = 0;
              try { window.__uiEvalClsBase = (performance.getEntriesByType("layout-shift") || []).filter((e) => !e.hadRecentInput).reduce((s, e) => s + (e.value || 0), 0); } catch { window.__uiEvalClsBase = 0; }
            });
            const nav = await send("Page.navigate", { url });
            if (nav.errorText) throw new Error(`navigate ${redactUrl(url)}: ${nav.errorText}`);
            await sleep(Math.min(waitMs, 650));
          } else {
            let done; const loaded = new Promise((r) => { done = r; });
            const offL = conn.on((m) => { if (m.sessionId === sessionId && m.method === "Page.loadEventFired") { offL(); done(); } });
            const nav = await send("Page.navigate", { url });
            if (nav.errorText) { offL(); throw new Error(`navigate ${redactUrl(url)}: ${nav.errorText}`); }
            await Promise.race([loaded, sleep(12_000)]); offL();
            currentDoc = nextDoc;
            await sleep(waitMs);
          }
          await evalJs(() => new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r))));
        },
        async setTheme(t) {
          await send("Emulation.setEmulatedMedia", { features: t ? [{ name: "prefers-color-scheme", value: t }] : [] });
          await evalJs((m, proj) => {
            const el = document.documentElement;
            if (!el) return;
            if (proj === "spawn" && m) { try { localStorage.setItem("spawn.theme", m); } catch {} window.dispatchEvent(new Event("spawn:theme-change")); }
            if (proj === "graft" && m) { try { localStorage.setItem("graft_theme", m); } catch {} }
            if (m) {
              if (proj !== "pa") { el.classList.toggle("dark", m === "dark"); el.setAttribute("data-theme", m); }
            } else if (proj === "pa") {
              el.classList.remove("dark"); el.removeAttribute("data-theme");
            }
          }, t, project);
          await sleep(240);
        },
        async screenshot(filePath) {
          const { data } = await send("Page.captureScreenshot", { format: "png" });
          fs.writeFileSync(filePath, Buffer.from(data, "base64"));
        },
        async close() {
          off();
          try { await conn.send("Target.closeTarget", { targetId }); } catch { /* gone */ }
          try { await conn.send("Target.disposeBrowserContext", { browserContextId }); } catch { /* gone */ }
        },
      };
    },
    async close() {
      try { await Promise.race([conn.send("Browser.close"), sleep(1500)]); } catch { /* gone */ }
      conn.close();
      await killAndRemove();
    },
  };
}

function domProbeFn(isMobile) {
  const cv = document.createElementNS("http://www.w3.org/1999/xhtml", "canvas"); cv.width = 1; cv.height = 1;
  const ctx = cv.getContext?.("2d", { willReadFrequently: true });
  const toRgba = (s) => {
    if (!ctx || !s || s === "transparent" || s === "none") return [0, 0, 0, 0];
    try { ctx.clearRect(0, 0, 1, 1); ctx.fillStyle = "#000"; ctx.fillStyle = s; ctx.fillRect(0, 0, 1, 1); const d = ctx.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; } catch { return [0, 0, 0, 0]; }
  };
  const over = (fg, bg) => { const a = fg[3] + bg[3] * (1 - fg[3]); return a <= 0 ? [255, 255, 255, 1] : [0, 1, 2].map((i) => (fg[i] * fg[3] + bg[i] * bg[3] * (1 - fg[3])) / a).concat(a); };
  const lum = (c) => { const f = (v) => { const s = v / 255; return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; }; return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2]); };
  const contrast = (a, b) => { const l1 = lum(a), l2 = lum(b); return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05); };
  const effBg = (el) => {
    const chain = [];
    for (let c = el; c && c.nodeType === 1; c = c.parentElement) { const bg = toRgba(getComputedStyle(c).backgroundColor); if (bg[3] > 0.01) chain.unshift(bg); if (bg[3] >= 0.99) break; }
    return chain.reduce((acc, c) => over(c, acc), matchMedia("(prefers-color-scheme: dark)").matches ? [17, 17, 19, 1] : [255, 255, 255, 1]);
  };
  const vis = (el) => {
    const r = el.getBoundingClientRect(); if (r.width <= 0 || r.height <= 0) return false;
    for (let c = el; c && c.nodeType === 1; c = c.parentElement) { const s = getComputedStyle(c); if (s.display === "none" || s.visibility === "hidden" || Number(s.opacity) < 0.15) return false; }
    return true;
  };
  const gp = (s, k) => (s.getPropertyValue(k) || s[k] || "").trim();
  const ds = document.documentElement ? getComputedStyle(document.documentElement) : null;
  const bs = document.body ? getComputedStyle(document.body) : null;
  const clipped = [], escaped = [], codeOverflow = [], codeTaBad = [], truncNoTitle = [], occluded = [], narrowFlex = [], interOverlap = [], codeHyphenWrap = [], crushedTabbar = [];
  const clippedRect = (el) => {
    const r = el.getBoundingClientRect(); let l = r.left, t = r.top, ri = r.right, b = r.bottom;
    for (let c = el.parentElement; c && c.nodeType === 1; c = c.parentElement) {
      const s = getComputedStyle(c); if (!["hidden", "clip", "auto", "scroll"].includes(s.overflowX) && !["hidden", "clip", "auto", "scroll"].includes(s.overflowY)) continue;
      const cr = c.getBoundingClientRect(); l = Math.max(l, cr.left); t = Math.max(t, cr.top); ri = Math.min(ri, cr.right); b = Math.min(b, cr.bottom); if (ri <= l || b <= t) return null;
    }
    return { left: l, top: t, right: ri, bottom: b };
  };
  for (const el of document.querySelectorAll("nav, [role=tablist], [role=radiogroup], header [role=group]")) {
    if (!vis(el) || el.closest(".sr-only, svg, aside, [data-mindmap-root]")) continue;
    const ctrls = [...el.querySelectorAll("button, a, [role=tab], [role=radio]")].filter((c) => vis(c) && !c.closest(".sr-only"));
    if (ctrls.length < 2) continue;
    const er = el.getBoundingClientRect();
    if (er.height > 72 || el.scrollWidth <= el.clientWidth + 6) continue;
    let clippedCount = 0, firstClipped = false;
    for (let idx = 0; idx < ctrls.length; idx += 1) {
      const cr = ctrls[idx].getBoundingClientRect();
      const visW = Math.max(0, Math.min(cr.right, er.right) - Math.max(cr.left, er.left));
      if (visW < cr.width - 3) clippedCount += 1;
      const isPrimary = idx === 0 || ctrls[idx].matches("[aria-pressed='true'], [aria-current='page'], [aria-selected='true'], [aria-checked='true']");
      if (isPrimary && cr.width > 8 && visW < cr.width * 0.75) firstClipped = true;
    }
    const narrowSqueeze = el.clientWidth < Math.min(window.innerWidth * 0.45, 220);
    const halfGone = clippedCount / ctrls.length >= 0.5 && el.clientWidth < window.innerWidth * 0.75;
    if (firstClipped || narrowSqueeze || halfGone) {
      const name = (el.getAttribute("aria-label") || ctrls.map((c) => (c.innerText || "").trim()).filter(Boolean).slice(0, 3).join("/")).slice(0, 24);
      crushedTabbar.push(`${name}(${Math.round(el.clientWidth)}/${Math.round(el.scrollWidth)}px,${clippedCount}/${ctrls.length}cut)`);
    }
  }
  for (const el of document.querySelectorAll("main, section, article, [role=region], div")) {
    if (!vis(el) || el.closest("svg, canvas, .overflow-x-auto, [data-mindmap-root], [data-spine-scroll-shell], [data-allow-x-scroll], .tabs, .xterm")) continue;
    const s = getComputedStyle(el);
    if (s.textOverflow !== "ellipsis" && (s.overflowX === "hidden" || s.overflowX === "clip") && el.clientWidth >= 80 && el.scrollWidth > el.clientWidth + 3) clipped.push(`${el.tagName.toLowerCase()}:${el.scrollWidth}>${el.clientWidth}`);
  }
  const cards = [...document.querySelectorAll("[class*='rounded-2xl'], [class*='rounded-card'], .card, .repo-card, article")].filter((c) => { const r = c.getBoundingClientRect(); return vis(c) && r.width >= 100 && r.height >= 24; });
  for (const c of cards) {
    const cr = c.getBoundingClientRect();
    if (!["auto", "scroll", "hidden", "clip"].includes(getComputedStyle(c).overflowX)) {
      for (const ch of c.querySelectorAll("table, pre, code, aside, section, dl, p, button, a, li, dd, span")) {
        if (ch.closest(".sr-only, .overflow-x-auto, [data-allow-x-scroll], pre") || !vis(ch)) continue;
        const chr = ch.getBoundingClientRect(), cs = getComputedStyle(ch);
        if (chr.right > cr.right + 3) escaped.push(`${ch.tagName.toLowerCase()}+${Math.round(chr.right - cr.right)}px`);
        else if (["LI", "DD", "DL", "SECTION"].includes(ch.tagName) && cs.overflowX === "visible" && cs.textOverflow !== "ellipsis" && ch.clientWidth >= 20 && ch.scrollWidth > ch.clientWidth + 4) escaped.push(`${ch.tagName.toLowerCase()}:${ch.scrollWidth}>${ch.clientWidth}`);
      }
    }
  }
  for (const hud of [...document.querySelectorAll("[data-mindmap-truth-legend], [data-hud], .floating-legend, [class*='legend']")].filter(vis)) {
    if (!["fixed", "absolute"].includes(getComputedStyle(hud).position)) continue;
    const hr = hud.getBoundingClientRect();
    for (const c of cards) {
      if (hud.contains(c) || c.contains(hud)) continue;
      const cr = c.getBoundingClientRect(), ix = Math.min(hr.right, cr.right) - Math.max(hr.left, cr.left), iy = Math.min(hr.bottom, cr.bottom) - Math.max(hr.top, cr.top);
      if (ix > 8 && iy > 8) occluded.push(`hud(${Math.round(ix)}x${Math.round(iy)})`);
    }
  }
  for (const el of document.querySelectorAll("span, p")) {
    if (!vis(el) || el.closest(".sr-only, svg, .overflow-x-auto, [data-allow-x-scroll]") || !["flex", "inline-flex"].includes(getComputedStyle(el.parentElement || el).display)) continue;
    const own = [...el.childNodes].filter((n) => n.nodeType === 3).map((n) => n.textContent.trim()).join(" ").trim(), r = el.getBoundingClientRect();
    if (own.length >= 16 && el.clientWidth > 0 && el.clientWidth < 48 && r.height > el.clientWidth * 2.5) narrowFlex.push(`${own.slice(0, 18)}(${el.clientWidth}x${Math.round(r.height)})`);
  }
  const interEls = [...document.querySelectorAll("a, button, input, select, [role=button]")].filter((el) => vis(el) && !el.closest(".sr-only, [aria-hidden='true']")).map((el) => ({ el, r: clippedRect(el) })).filter((x) => x.r && x.r.right - x.r.left > 4 && x.r.bottom - x.r.top > 4).sort((a, b) => a.r.top - b.r.top);
  for (let i = 0; i < interEls.length && interOverlap.length < 5; i += 1) for (let j = i + 1; j < interEls.length && interOverlap.length < 5; j += 1) {
    const a = interEls[i], b = interEls[j];
    if (b.r.top >= a.r.bottom - 6) break;
    const ix = Math.min(a.r.right, b.r.right) - Math.max(a.r.left, b.r.left), iy = Math.min(a.r.bottom, b.r.bottom) - Math.max(a.r.top, b.r.top);
    if (!a.el.contains(b.el) && !b.el.contains(a.el) && ix > 6 && iy > 6) interOverlap.push(`${(a.el.innerText || a.el.getAttribute("aria-label") || a.el.tagName).trim().slice(0, 12)}<>${(b.el.innerText || b.el.getAttribute("aria-label") || b.el.tagName).trim().slice(0, 12)}(${Math.round(ix)}x${Math.round(iy)})`);
  }
  for (const el of document.querySelectorAll("code, pre, .mono")) {
    if (!vis(el)) continue;
    const cs = getComputedStyle(el), ta = gp(cs, "text-autospace");
    if (ta && ta !== "no-autospace") codeTaBad.push(`${el.tagName.toLowerCase()}:${ta}`);
    if (el.tagName === "CODE" && !el.closest("pre") && !el.closest("[data-allow-x-scroll]") && el.parentElement && el.getBoundingClientRect().right > el.parentElement.getBoundingClientRect().right + 3) codeOverflow.push((el.textContent || "").trim().slice(0, 24));
    if (el.tagName === "CODE" && !el.closest("pre") && cs.whiteSpace !== "nowrap" && typeof document.createRange === "function") {
      const w = document.createTreeWalker(el, 4); let n, m;
      while ((n = w.nextNode()) && codeHyphenWrap.length < 5) for (const re = /--[a-z0-9][a-z0-9-]*/gi; (m = re.exec(n.nodeValue || ""));) {
        const rg = document.createRange(); rg.setStart(n, m.index); rg.setEnd(n, m.index + m[0].length);
        const rcs = [...rg.getClientRects()].filter((rc) => rc.width > 0 && rc.height > 0);
        if (rcs.length > 1 && Math.max(...rcs.map((rc) => rc.top)) - Math.min(...rcs.map((rc) => rc.top)) > 4) { codeHyphenWrap.push(m[0].slice(0, 20)); break; }
      }
    }
  }
  for (const el of document.querySelectorAll(".truncate, [class*='truncate']")) {
    if (vis(el) && el.getBoundingClientRect().width > 4 && el.scrollWidth > el.clientWidth + 2 && !el.getAttribute("title") && !el.closest("[title]")) truncNoTitle.push((el.textContent || "").trim().slice(0, 28));
  }
  const hiddenNav = isMobile ? [...document.querySelectorAll("nav a")].filter((a) => { for (let c = a; c && c.nodeType === 1 && c.tagName !== "BODY"; c = c.parentElement) if (getComputedStyle(c).display === "none") return true; return false; }).length : 0;
  const hasMenu = Boolean([...document.querySelectorAll("button[aria-expanded], button[aria-controls], button[aria-label*='menu' i], button[aria-label*='菜单'], button[aria-label*='导航'], [data-mobile-menu], details > summary, .menu-toggle, .hamburger")].find(vis));
  const h1Conflict = [...document.querySelectorAll("h1")].filter((h) => vis(h) && getComputedStyle(h).whiteSpace === "nowrap").map((h) => (h.textContent || "").trim().slice(0, 24));
  const wideProse = [...document.querySelectorAll("main p, article p, .md p")].filter((p) => {
    if (!vis(p) || (p.textContent || "").trim().length < 90) return false;
    const cs = getComputedStyle(p);
    if (ctx) ctx.font = cs.font || `${cs.fontStyle || "normal"} ${cs.fontWeight || "400"} ${cs.fontSize || "15px"} ${cs.fontFamily || "sans-serif"}`;
    return p.getBoundingClientRect().width / ((ctx && ctx.measureText("0").width) || (parseFloat(cs.fontSize) || 15) * 0.55) > 70;
  }).length;
  const brokenImages = [...document.querySelectorAll("img")].filter((i) => vis(i) && i.complete && i.naturalWidth === 0).length;
  const contrastVeto = [], contrastWarn = [], seen = new Set();
  for (const el of document.querySelectorAll("p, span, a, button, h1, h2, h3, h4, td, th, li, label")) {
    if (!vis(el) || el.closest(".sr-only, svg") || el.hasAttribute("disabled") || getComputedStyle(el).pointerEvents === "none") continue;
    const r = el.getBoundingClientRect(), own = [...el.childNodes].filter((n) => n.nodeType === 3).map((n) => n.textContent.trim()).join(" ").trim();
    const key = `${own.slice(0, 18)}|${Math.round(r.x)}|${Math.round(r.y)}`;
    if (r.width <= 4 || r.height <= 4 || r.bottom < 0 || r.top > window.innerHeight || own.length < 2 || seen.has(key)) continue;
    seen.add(key);
    const cs = getComputedStyle(el), bg = effBg(el), cr = contrast(over(toRgba(cs.color), bg), bg);
    const fs = parseFloat(cs.fontSize) || 14, fw = parseInt(cs.fontWeight, 10) || 400;
    if (cr < 3.0) contrastVeto.push(`${own.slice(0, 18)}(${cr.toFixed(2)})`);
    else if (cr < (fs >= 24 || (fs >= 18.66 && fw >= 700) ? 3.0 : 4.5)) contrastWarn.push(`${own.slice(0, 18)}(${cr.toFixed(2)})`);
  }
  const touchVeto = [], touchWarn = [], bloatedControl = [], rowHeightSkew = [], competingPrimary = [];
  const effectiveHit = (el) => {
    const r = el.getBoundingClientRect();
    let hitW = r.width, hitH = r.height;
    for (const pseudo of ["::before", "::after"]) {
      const ps = getComputedStyle(el, pseudo);
      if (ps && ps.content && ps.content !== "none" && ps.content !== "normal" && ps.pointerEvents !== "none" && (ps.position === "absolute" || ps.position === "fixed")) {
        const pw = parseFloat(ps.width) || 0, ph = parseFloat(ps.height) || 0;
        if (pw > hitW) hitW = pw;
        if (ph > hitH) hitH = ph;
      }
    }
    return { r, hitW, hitH };
  };
  const hasPaintedBox = (el) => {
    const cs = getComputedStyle(el);
    const bw = Math.max(parseFloat(cs.borderTopWidth) || 0, parseFloat(cs.borderBottomWidth) || 0);
    if (bw > 0 || (cs.boxShadow && cs.boxShadow !== "none")) return true;
    const bg = toRgba(cs.backgroundColor);
    if (bg[3] <= 0.04) return false;
    const parentBg = el.parentElement ? effBg(el.parentElement) : [255, 255, 255, 1];
    const shown = over(bg, parentBg);
    return Math.abs(shown[0] - parentBg[0]) + Math.abs(shown[1] - parentBg[1]) + Math.abs(shown[2] - parentBg[2]) >= 8;
  };
  const shallowRowLca = (a, b) => {
    const anc = [];
    for (let c = a.parentElement, d = 0; c && d < 5 && c.tagName !== "BODY" && c.tagName !== "MAIN"; c = c.parentElement, d += 1) anc.push(c);
    for (let c = b.parentElement, d = 0; c && d < 5 && c.tagName !== "BODY" && c.tagName !== "MAIN"; c = c.parentElement, d += 1) {
      if (anc.includes(c)) {
        const hr = c.getBoundingClientRect().height;
        return hr > 0 && hr <= 88 ? c : null;
      }
    }
    return null;
  };
  const rowItems = [];
  const primaryClusters = new Map();
  for (const el of document.querySelectorAll("button, a, [role=button]")) {
    if (!vis(el) || el.closest(".sr-only")) continue;
    const { r, hitW, hitH } = effectiveHit(el);
    const ownText = (el.innerText || "").trim().replace(/\s+/g, " ");
    const lbl = (ownText || el.getAttribute("aria-label") || "").trim().slice(0, 18);
    if (r.height <= 0 || !lbl) continue;
    const isCtrl = el.matches("button, [role=button], nav a, header a, .btn, [class*='btn'], a[class*='rounded-chip'], a[class*='rounded-control']");
    const cs = getComputedStyle(el), fs = parseFloat(cs.fontSize) || 14;
    const isTileOrCard = Boolean(el.closest("[data-mindmap-node]")) || r.height >= 64 || (el.querySelectorAll("div, p").length >= 1 && r.height >= 52);
    const painted = hasPaintedBox(el);
    if (isMobile && isCtrl) {
      const inZoomNode = Boolean(el.closest("[data-mindmap-node]"));
      const checkH = inZoomNode ? Math.max(el.offsetHeight, hitH) : hitH;
      const checkW = inZoomNode ? Math.max(el.offsetWidth, hitW) : hitW;
      if (checkH < 28 || checkW < 28 || (!inZoomNode && r.height < 18)) touchVeto.push(`${lbl}(${Math.round(checkW)}x${Math.round(checkH)}px)`);
      else if (checkH < 44) touchWarn.push(`${lbl}(${Math.round(checkH)}px)`);
      const inSidebar = Boolean(el.closest("aside"));
      if (!isTileOrCard && !inSidebar && painted && ownText.length > 0 && ((fs <= 11.5 && r.height >= 36 && r.height / fs >= 3.2) || (fs <= 12.2 && r.height >= 42 && r.height / fs >= 3.45)) && bloatedControl.length < 6) {
        bloatedControl.push(`${lbl}(${Math.round(r.height)}px/${fs.toFixed(0)}px)`);
      }
    }
    if (!isTileOrCard && !el.closest("aside") && painted && isCtrl && r.height >= 18 && r.height <= 52) {
      rowItems.push({ el, lbl, r, midY: (r.top + r.bottom) / 2, interactive: true });
    }
    if (isCtrl && r.top >= 0 && r.bottom <= window.innerHeight && r.width >= 52 && r.height >= 24 && r.height <= 56) {
      const bg = toRgba(cs.backgroundColor);
      const chroma = Math.max(bg[0], bg[1], bg[2]) - Math.min(bg[0], bg[1], bg[2]);
      const isDestructiveRed = bg[0] > bg[1] * 1.6 && bg[0] > bg[2] * 1.6;
      if (bg[3] >= 0.85 && chroma >= 35 && lum(bg) <= 0.35 && !isDestructiveRed) {
        const region = el.closest("header, aside, nav, section, article, [data-testid='fleet-ops-banner'], [data-testid='attention-entry-banner']") || el.parentElement;
        if (region && !primaryClusters.has(region)) primaryClusters.set(region, `${lbl}(${Math.round(r.height)}px)`);
      }
    }
  }
  if (primaryClusters.size >= 2) competingPrimary.push(...[...primaryClusters.values()].slice(0, 4));
  for (const pill of document.querySelectorAll("span, div")) {
    if (!vis(pill) || pill.closest(".sr-only, aside, button, a, [role=button], svg, pre, code") || pill.children.length > 2 || pill.querySelector("div, p, section, ul, table")) continue;
    const r = pill.getBoundingClientRect();
    if (r.height < 16 || r.height > 34 || r.width < 24 || r.width > 240) continue;
    const lbl = (pill.innerText || "").trim().replace(/\s+/g, " ").slice(0, 14);
    if (lbl.length >= 2 && hasPaintedBox(pill)) {
      rowItems.push({ el: pill, lbl, r, midY: (r.top + r.bottom) / 2, interactive: false });
    }
  }
  for (let i = 0; i < rowItems.length && rowHeightSkew.length < 6; i += 1) {
    for (let j = i + 1; j < rowItems.length && rowHeightSkew.length < 6; j += 1) {
      const a = rowItems[i], b = rowItems[j];
      if (!a.interactive && !b.interactive) continue;
      if (Math.abs(a.midY - b.midY) > 10 || a.el.contains(b.el) || b.el.contains(a.el)) continue;
      if (!shallowRowLca(a.el, b.el)) continue;
      const hi = Math.max(a.r.height, b.r.height), lo = Math.min(a.r.height, b.r.height);
      if (hi / lo >= 1.7 && hi - lo >= 14) {
        const big = a.r.height >= b.r.height ? a : b, sml = big === a ? b : a;
        rowHeightSkew.push(`${big.lbl}(${Math.round(big.r.height)}px)<>${sml.lbl}(${Math.round(sml.r.height)}px)`);
      }
    }
  }
  let cls = Number(window.__uiEvalCls || 0);
  try {
    const total = (performance.getEntriesByType("layout-shift") || []).filter((e) => !e.hadRecentInput).reduce((s, e) => s + (e.value || 0), 0);
    cls = Math.max(cls, Math.max(0, total - Number(window.__uiEvalClsBase || 0)));
  } catch { /* ignore */ }
  const txt = (document.body?.innerText || "").trim();
  const leaks = [/```pa-card/, /pa-card\s*\{/, /\bHTTP\s+404\b/i, /API endpoint not found/i, /Invalid .* response/, /Something went wrong/i, /\bNaN\b/, /AbortError/, /MiniMonitor/].filter((re) => re.test(txt)).map(String);
  return {
    rootOverflow: (document.documentElement?.scrollWidth ?? 0) > window.innerWidth + 1 || (document.body?.scrollWidth ?? 0) > window.innerWidth + 1,
    clipped: clipped.slice(0, 5), crushedTabbar: crushedTabbar.slice(0, 5), escaped: escaped.slice(0, 5), occluded: occluded.slice(0, 5),
    interOverlap: interOverlap.slice(0, 5), narrowFlex: narrowFlex.slice(0, 5), codeHyphenWrap: codeHyphenWrap.slice(0, 5),
    codeOverflow: codeOverflow.slice(0, 5), truncNoTitle: truncNoTitle.slice(0, 5), mobileNavDrop: isMobile && hiddenNav > 0 && !hasMenu,
    autospaceDoc: ds ? gp(ds, "text-autospace") : "", autospaceBody: bs ? gp(bs, "text-autospace") : "", fontSynthWeight: ds ? gp(ds, "font-synthesis-weight") : "",
    codeTaBad: codeTaBad.slice(0, 5), h1Conflict: h1Conflict.slice(0, 3), wideProse, brokenImages, cls: Number(cls.toFixed(4)),
    contrastVeto: contrastVeto.slice(0, 6), contrastWarn: contrastWarn.slice(0, 6), touchVeto: touchVeto.slice(0, 6), touchWarn: touchWarn.slice(0, 6),
    bloatedControl: bloatedControl.slice(0, 6), rowHeightSkew: rowHeightSkew.slice(0, 6), competingPrimary: competingPrimary.slice(0, 4), leaks, textLen: txt.length,
  };
}

function xrayProbeFn(isMobile) {
  const de = document.documentElement, body = document.body;
  if (!de || !body) return { viewport: { w: window.innerWidth, h: window.innerHeight, mobile: isMobile }, theme: "unknown", scroll: { w: 0, h: 0 }, bodyTypography: null, headingCount: 0, headings: [], landmarks: [], cardGapsPx: [], contrastNearEdge: [], mobileHitTargets: [] };
  const rectOf = (el) => { const r = el.getBoundingClientRect(); return { x: Math.round(r.x), y: Math.round(r.y), w: Math.round(r.width), h: Math.round(r.height) }; };
  const vis = (el) => {
    const r = el.getBoundingClientRect(); if (r.width <= 0 || r.height <= 0) return false;
    for (let c = el; c && c.nodeType === 1; c = c.parentElement) { const s = getComputedStyle(c); if (s.display === "none" || s.visibility === "hidden" || Number(s.opacity) < 0.15) return false; }
    return true;
  };
  const cv = document.createElementNS("http://www.w3.org/1999/xhtml", "canvas"); cv.width = 1; cv.height = 1;
  const ctx = cv.getContext?.("2d", { willReadFrequently: true });
  const toRgba = (s) => { if (!ctx || !s || s === "transparent" || s === "none") return [0, 0, 0, 0]; try { ctx.clearRect(0, 0, 1, 1); ctx.fillStyle = "#000"; ctx.fillStyle = s; ctx.fillRect(0, 0, 1, 1); const d = ctx.getImageData(0, 0, 1, 1).data; return [d[0], d[1], d[2], d[3] / 255]; } catch { return [0, 0, 0, 0]; } };
  const over = (fg, bg) => { const a = fg[3] + bg[3] * (1 - fg[3]); return a <= 0 ? [255, 255, 255, 1] : [0, 1, 2].map((i) => (fg[i] * fg[3] + bg[i] * bg[3] * (1 - fg[3])) / a).concat(a); };
  const lum = (c) => { const f = (v) => { const s = v / 255; return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4; }; return 0.2126 * f(c[0]) + 0.7152 * f(c[1]) + 0.0722 * f(c[2]); };
  const crOf = (a, b) => { const l1 = lum(a), l2 = lum(b); return (Math.max(l1, l2) + 0.05) / (Math.min(l1, l2) + 0.05); };
  const effBg = (el) => { const ch = []; for (let c = el; c && c.nodeType === 1; c = c.parentElement) { const bg = toRgba(getComputedStyle(c).backgroundColor); if (bg[3] > 0.01) ch.unshift(bg); if (bg[3] >= 0.99) break; } return ch.reduce((acc, c) => over(c, acc), matchMedia("(prefers-color-scheme: dark)").matches ? [17, 17, 19, 1] : [255, 255, 255, 1]); };
  const ds = getComputedStyle(de), bs = getComputedStyle(body), bodyLum = lum(effBg(body));
  const theme = de.getAttribute("data-theme") || (de.classList.contains("dark") || ds.colorScheme === "dark" || bodyLum < 0.2 ? "dark" : "light");
  const headings = [...document.querySelectorAll("h1, h2, h3")].filter(vis).slice(0, 12).map((h) => {
    const cs = getComputedStyle(h);
    return { tag: h.tagName.toLowerCase(), text: (h.textContent || "").trim().slice(0, 40), rect: rectOf(h), font: cs.fontFamily.split(",")[0].trim(), size: cs.fontSize, lh: cs.lineHeight, weight: cs.fontWeight, ls: cs.letterSpacing };
  });
  const landmarks = [...document.querySelectorAll("header, nav, main, aside, footer")].filter(vis).slice(0, 8).map((el) => ({ tag: el.tagName.toLowerCase(), rect: rectOf(el) }));
  const cards = [...document.querySelectorAll("main [class*='rounded-card'], main [class*='rounded-2xl'], main article, main section")].filter((el) => vis(el) && el.getBoundingClientRect().height >= 40).slice(0, 12);
  const cardGapsPx = [];
  for (let i = 1; i < cards.length; i += 1) {
    const prev = cards[i - 1].getBoundingClientRect(), cur = cards[i].getBoundingClientRect();
    if (cur.top >= prev.bottom - 2 && Math.abs(cur.left - prev.left) < 40) cardGapsPx.push(Math.round(cur.top - prev.bottom));
  }
  const contrastNearEdge = [];
  for (const el of document.querySelectorAll("p, span, a, button, td, th, label")) {
    if (!vis(el) || el.closest(".sr-only, svg") || contrastNearEdge.length >= 10) continue;
    const own = [...el.childNodes].filter((n) => n.nodeType === 3).map((n) => n.textContent.trim()).join(" ").trim();
    if (own.length < 2) continue;
    const bg = effBg(el), cr = crOf(over(toRgba(getComputedStyle(el).color), bg), bg);
    if (cr >= 4.5 && cr < 5.5) contrastNearEdge.push({ text: own.slice(0, 22), ratio: Number(cr.toFixed(2)) });
  }
  const mobileHitTargets = isMobile ? [...document.querySelectorAll("button, nav a, header a, [role=button]")].filter((el) => vis(el) && !el.closest(".sr-only")).map((el) => {
    const r = el.getBoundingClientRect(), label = ((el.innerText || "").trim() || (el.getAttribute("aria-label") || "").trim() || el.tagName).slice(0, 20);
    return { label, w: Math.round(r.width), h: Math.round(r.height) };
  }).sort((a, b) => Math.min(a.w, a.h) - Math.min(b.w, b.h)).slice(0, 15) : [];
  return {
    viewport: { w: window.innerWidth, h: window.innerHeight, mobile: isMobile }, theme,
    scroll: { w: de.scrollWidth, h: de.scrollHeight },
    bodyTypography: { font: bs.fontFamily.split(",")[0].trim(), size: bs.fontSize, lh: bs.lineHeight, weight: bs.fontWeight },
    headingCount: document.querySelectorAll("h1, h2, h3").length,
    headings, landmarks, cardGapsPx: cardGapsPx.slice(0, 10), contrastNearEdge, mobileHitTargets,
  };
}

export function evaluateViewL1(view, vpName, d, errors, httpErrors) {
  const vetos = [], warns = [];
  let pass = 0;
  const rules = [
    ["veto", "root_overflow", d.rootOverflow, "scrollWidth > innerWidth"], ["veto", "card_escape", d.escaped.length > 0, d.escaped.join(", ")],
    ["veto", "clipped_container", d.clipped.length > 0, d.clipped.join(", ")], ["veto", "crushed_nav_or_tabbar", (d.crushedTabbar?.length ?? 0) > 0, (d.crushedTabbar ?? []).join(", ")], ["veto", "code_overflow", d.codeOverflow.length > 0, d.codeOverflow.join(", ")],
    ["veto", "overlay_occlusion", d.occluded.length > 0, d.occluded.join(", ")], ["veto", "interactive_overlap", (d.interOverlap?.length ?? 0) > 0, (d.interOverlap ?? []).join(", ")], ["veto", "mobile_nav_drop", d.mobileNavDrop, "nav links hidden at 390px without menu trigger"],
    ["veto", "text_autospace_doc", d.autospaceDoc !== "normal" || (d.autospaceBody && d.autospaceBody !== "normal"), `html=${d.autospaceDoc || "unset"}`],
    ["veto", "code_autospace_bad", d.codeTaBad.length > 0, d.codeTaBad.join(", ")], ["veto", "font_synthesis_weight", d.fontSynthWeight !== "none", `weight=${d.fontSynthWeight || "unset"}`],
    ["veto", "contrast_below_3", d.contrastVeto.length > 0, d.contrastVeto.join(", ")], ["veto", "broken_image", d.brokenImages > 0, `${d.brokenImages} broken img`],
    ["veto", "touch_target_below_28", d.touchVeto.length > 0, d.touchVeto.join(", ")], ["veto", "console_or_page_error", errors.length > 0, errors.slice(0, 2).join(" | ")],
    ["veto", "http_error", httpErrors.length > 0, httpErrors.slice(0, 2).join(" | ")], ["veto", "raw_jargon_or_protocol_leak", d.leaks.length > 0, d.leaks.join(", ")],
    ["warn", "truncated_no_title", d.truncNoTitle.length > 0, d.truncNoTitle.join(", ")], ["warn", "heading_wrap_conflict", d.h1Conflict.length > 0, d.h1Conflict.join(", ")],
    ["warn", "wide_prose", d.wideProse > 0, `${d.wideProse} paragraph(s) >70ch`], ["warn", "cls_high", d.cls > 0.05, `CLS=${d.cls}`],
    ["warn", "contrast_below_4_5", d.contrastWarn.length > 0, d.contrastWarn.join(", ")], ["warn", "touch_target_below_44", d.touchWarn.length > 0, d.touchWarn.join(", ")],
    ["warn", "narrow_text_collapse", (d.narrowFlex?.length ?? 0) > 0, (d.narrowFlex ?? []).join(", ")], ["warn", "code_flag_wrap", (d.codeHyphenWrap?.length ?? 0) > 0, (d.codeHyphenWrap ?? []).join(", ")],
    ["warn", "bloated_control_box", (d.bloatedControl?.length ?? 0) > 0, (d.bloatedControl ?? []).join(", ")],
    ["warn", "row_control_height_skew", (d.rowHeightSkew?.length ?? 0) > 0, (d.rowHeightSkew ?? []).join(", ")],
    ["warn", "competing_primary_cta", (d.competingPrimary?.length ?? 0) > 0, (d.competingPrimary ?? []).join(" vs ")],
  ];
  for (const [sev, code, failed, detail] of rules) { if (failed) (sev === "veto" ? vetos : warns).push({ code, view, detail }); else pass += 1; }
  return { view, viewport: vpName, vetos, warns, pass, metrics: d, errors, httpErrors };
}

const originGuardedStorage = (url, entries) => {
  const origin = new URL(url).origin;
  const sets = entries.filter(([, v]) => v).map(([k, v]) => `localStorage.setItem(${JSON.stringify(k)},${JSON.stringify(v)});`).join("");
  return sets ? `try{if(location.origin===${JSON.stringify(origin)}){${sets}}}catch{}` : "";
};

export function projectConfig(name, opts = {}) {
  const clean = (u) => u.replace(/\/+$/, "");
  const spawnUrl = clean(process.env.SPAWN_EVAL_URL || "https://spawn.chenllm.com");
  const graftUrl = clean(process.env.GRAFT_EVAL_URL || "https://graft.chenllm.com");
  const spawnTok = (process.env.SPAWN_EVAL_TOKEN || process.env.SPAWN_SERVE_TOKEN || "").trim();
  const paTok = (process.env.PA_EVAL_TOKEN || "").trim();
  const graftTok = (process.env.GRAFT_EVAL_TOKEN || "").trim();
  const linuxUrl = clean(process.env.LINUX_EVAL_URL || "https://linux.chenllm.com");
  const spawnRoutes = ["fleet", "inbox", "agents", "missions", "graft", "hardware", "cost", "grading", "features", "scorecard", "sessions", "automation", "settings", "show"]
    .map((id) => ({ id, path: `/#/${id}`, dark: ["fleet", "agents", "grading", "missions"].includes(id) }));
  const chenRoutes = [{ id: "home", path: "/", light: true }, ...(opts.includeLinux ? [{ id: "linux", base: linuxUrl, path: "/" }] : [])];
  return {
    spawn: { url: spawnUrl, initJs: originGuardedStorage(spawnUrl, [["spawn.locale", "zh"], ["spawn.serve.token", spawnTok]]), routes: spawnRoutes },
    pa: { url: clean(process.env.PA_EVAL_URL || "https://pa.chenllm.com"), initJs: "", routes: [{ id: "home", path: paTok ? `/#k=${encodeURIComponent(paTok)}` : "/", dark: true }] },
    creator: { url: clean(process.env.CREATOR_EVAL_URL || "https://creator.chenllm.com"), initJs: "", routes: [{ id: "gallery", path: "/" }, { id: "blind-empty", path: "/p/b/" }] },
    graft: { url: graftUrl, initJs: originGuardedStorage(graftUrl, [["graft_token", graftTok]]), routes: [{ id: "repos", path: "/", light: true }] },
    "chenllm.com": { url: clean(process.env.CHENLLM_EVAL_URL || "https://chenllm.com"), initJs: "", routes: chenRoutes },
  }[name];
}

export function resolveCommit(targetUrl, project = "") {
  if (process.env.UI_EVAL_COMMIT_MAP?.trim()) {
    try { const m = JSON.parse(process.env.UI_EVAL_COMMIT_MAP); if (project && typeof m?.[project] === "string" && m[project].trim()) return m[project].trim().slice(0, 12); } catch { /* ignore bad map */ }
  }
  if (process.env.UI_EVAL_COMMIT?.trim()) return process.env.UI_EVAL_COMMIT.trim().slice(0, 12);
  if (/^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/.test(targetUrl)) { try { return execFileSync("git", ["rev-parse", "--short=12", "HEAD"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim(); } catch { /* ignore */ } }
  return "live";
}

export function resolveL15(rawL15, evaluatedCommit) {
  if (!rawL15 || typeof rawL15 !== "object") return { active: null, expired: false, reason: null };
  const pin = typeof rawL15.pinned_commit === "string" ? rawL15.pinned_commit.trim().toLowerCase() : "";
  const cur = String(evaluatedCommit || "").trim().toLowerCase();
  if (pin && pin !== "live") {
    if (!cur || cur === "live") return { active: null, expired: true, reason: "l15_unverified_live_commit" };
    if (pin.slice(0, 12) !== cur.slice(0, 12)) return { active: null, expired: true, reason: "l15_commit_drift" };
  }
  return { active: rawL15, expired: false, reason: null };
}

export function aggregateProject(project, targetUrl, views, l15, opts = {}) {
  const evaluated_commit = opts.commit ?? resolveCommit(targetUrl, project);
  const { active: l15Active, expired: l15Expired, reason: l15ExpiredReason } = resolveL15(l15, evaluated_commit);
  const allV = views.flatMap((v) => v.vetos), allW = views.flatMap((v) => v.warns), has = (l, c) => l.some((x) => x.code === c);
  const mob = views.filter((v) => v.viewport === "mobile" || v.viewport === "foldable" || v.viewport === "tablet"), mobV = mob.flatMap((v) => v.vetos), mobW = mob.flatMap((v) => v.warns);
  const l1_counts = { veto: allV.length, warn: allW.length, pass: views.reduce((s, v) => s + v.pass, 0) };
  const l1_verdict = l1_counts.veto > 0 ? { kind: "Veto", redline: allV[0].code, view: allV[0].view } : l1_counts.warn > 0 ? { kind: "Warn", count: l1_counts.warn } : { kind: "Pass" };
  const axes = {
    hierarchy_signal: (views.every((v) => v.metrics.textLen > 40) && !has(allV, "console_or_page_error") && !has(allV, "http_error") ? 1 : 0) + (!has(allV, "raw_jargon_or_protocol_leak") && !has(allV, "overlay_occlusion") && !has(allV, "interactive_overlap") ? 1 : 0) + (!has(allW, "heading_wrap_conflict") && !has(allW, "truncated_no_title") && !has(allW, "row_control_height_skew") && !has(allW, "competing_primary_cta") ? 1 : 0),
    rhythm_optical: (!has(allV, "root_overflow") ? 1 : 0) + (!has(allV, "card_escape") && !has(allV, "clipped_container") && !has(allV, "crushed_nav_or_tabbar") && !has(allV, "code_overflow") ? 1 : 0) + (!has(allW, "wide_prose") && !has(allW, "cls_high") && !has(allW, "narrow_text_collapse") && !has(allW, "bloated_control_box") ? 1 : 0),
    feel_ergonomics: (!has(allV, "touch_target_below_28") ? 1 : 0) + (!has(allW, "touch_target_below_44") ? 1 : 0) + (!has(allV, "mobile_nav_drop") && !has(allV, "broken_image") ? 1 : 0),
    type_surface: (!has(allV, "text_autospace_doc") && !has(allV, "code_autospace_bad") && !has(allV, "font_synthesis_weight") ? 1 : 0) + (!has(allV, "contrast_below_3") ? 1 : 0) + (!has(allW, "contrast_below_4_5") && !has(allW, "code_flag_wrap") ? 1 : 0),
    mobile_resilience: (mob.length > 0 && !has(mobV, "root_overflow") && !has(mobV, "mobile_nav_drop") ? 1 : 0) + (mob.length > 0 && !has(mobV, "card_escape") && !has(mobV, "clipped_container") && !has(mobV, "crushed_nav_or_tabbar") && !has(mobV, "touch_target_below_28") ? 1 : 0) + (mob.length > 0 && !has(mobV, "console_or_page_error") && !has(mobV, "http_error") && !has(mobW, "touch_target_below_44") ? 1 : 0),
    benchmark_fit: 0,
  };
  if (l15Active?.axes && typeof l15Active.axes === "object") {
    for (const k of Object.keys(axes)) if (typeof l15Active.axes[k] === "number" && Number.isFinite(l15Active.axes[k])) axes[k] = clamp(l15Active.axes[k], 0, 5);
  }
  const abWin = l15Active?.l15_ab_win_or_tie === true;
  const l2Pass = opts.l2 ? opts.l2.l2_chaos_pass === true : l15Active?.l2_chaos_pass === true;
  const l3Pass = l15Active?.l3_telemetry_pass === true;
  const [ceiling_cap, ceiling_reason] = l1_counts.veto > 0 ? [49, "open_l1_veto"] : l1_counts.warn > 0 ? [69, "open_l1_warn"]
    : !abWin ? [74, l15Expired ? l15ExpiredReason : "no_l15_benchmark_ab"] : !l2Pass ? [79, opts.l2 ? "l2_drill_failed" : "no_l2_chaos_pass"]
    : !l3Pass ? [84, "no_l3_telemetry"] : [94, "full_l1_to_l3_verified"];
  const score = Math.min(Math.round((Object.values(axes).reduce((a, b) => a + b, 0) / 30) * 94), ceiling_cap);
  const grade = score <= 39 ? { kind: "L0_Broken" } : score <= 59 ? { kind: "L1_Functional" } : score <= 74 ? { kind: "L2_Clear" } : score <= 84 ? { kind: "L3_Crafted" } : { kind: "L4_Signature" };
  const l15Text = (k) => (typeof l15Active?.[k] === "string" && l15Active[k].trim() ? l15Active[k].trim() : "");
  const top_bottleneck = l1_counts.veto > 0 ? `${allV[0].code} @ ${allV[0].view}: ${allV[0].detail}` : l1_counts.warn > 0 ? `${allW[0].code} @ ${allW[0].view}: ${allW[0].detail}` : l15Text("top_bottleneck") || `capped by ${ceiling_reason}`;
  const next_upgrade = l1_counts.veto > 0 ? `fix ${l1_counts.veto} L1 veto(s) starting with ${allV[0].code}` : l1_counts.warn > 0 ? `clear ${l1_counts.warn} L1 warn(s) starting with ${allW[0].code}` : l15Text("next_upgrade") || (ceiling_reason === "no_l15_benchmark_ab" || l15Expired ? "run cross-family L1.5 blind A/B benchmark" : ceiling_reason === "no_l2_chaos_pass" || ceiling_reason === "l2_drill_failed" ? "pass L2 5s comprehension & chaos drills" : ceiling_reason === "no_l3_telemetry" ? "wire L3 live friction telemetry" : "maintain L4 benchmark craft");
  return { project, target_url: targetUrl, evaluated_commit, views_checked: views.length, l1_verdict, l1_counts, score, ceiling_cap, ceiling_reason, grade, axes, top_bottleneck, next_upgrade };
}

async function runL2Drills(page, project, cfg, vpName) {
  const drills = [];
  const step = async (name, setup, act) => {
    try {
      if (setup) await setup();
      page.clearErrors();
      const t0 = Date.now();
      const detail = await act();
      const elapsed_ms = Date.now() - t0;
      drills.push({ name, ok: elapsed_ms < 2500 && page.errors.length === 0 && detail !== false, elapsed_ms, detail: String(detail ?? "ok") });
    } catch (e) { drills.push({ name, ok: false, elapsed_ms: 0, detail: scrubSecrets(e?.message ?? e).slice(0, 120) }); }
  };
  if (vpName === "desktop") {
    if (project === "spawn") {
      await step("route-switch-missions", null, async () => { await page.goto(`${cfg.url}/#/missions`, 450); return await page.evalJs(() => document.documentElement.scrollWidth <= window.innerWidth + 1); });
      await step("theme-roundtrip", null, async () => {
        try {
          await page.setTheme("dark");
          const darkOk = await page.evalJs(() => document.documentElement.scrollWidth <= window.innerWidth + 1);
          await page.setTheme("light");
          const lightOk = await page.evalJs(() => document.documentElement.scrollWidth <= window.innerWidth + 1);
          return darkOk && lightOk;
        } finally { await page.setTheme("light").catch(() => {}); }
      });
    } else if (project === "graft") {
      await step("theme-btn-roundtrip", () => page.goto(`${cfg.url}/`, 500), () => page.evalJs(() => {
        const btn = document.querySelector("#themeBtn");
        if (!btn || btn.closest("[hidden]")) return false;
        const r = btn.getBoundingClientRect(); if (r.width <= 0 || r.height <= 0) return false;
        const before = document.documentElement.getAttribute("data-theme");
        btn.click(); const mid = document.documentElement.getAttribute("data-theme");
        btn.click(); const after = document.documentElement.getAttribute("data-theme");
        return before !== mid && before === after && document.documentElement.scrollWidth <= window.innerWidth + 1;
      }));
    } else if (project === "pa") {
      await step("composer-and-chips", () => page.goto(`${cfg.url}${cfg.routes[0].path}`, 500), () => page.evalJs(() => {
        const ta = document.querySelector("#composer"); if (!ta) return false;
        ta.focus(); return document.activeElement === ta && document.querySelectorAll("#quickChips .chip").length >= 1;
      }));
    } else if (project === "creator") {
      await step("gallery-nav-interactive", () => page.goto(`${cfg.url}/`, 500), () => page.evalJs(() => document.querySelectorAll("a, button").length > 0 && document.documentElement.scrollWidth <= window.innerWidth + 1));
    } else if (project === "chenllm.com") {
      await step("anchor-nav-no-overflow", () => page.goto(`${cfg.url}/`, 500), () => page.evalJs(() => {
        const a = document.querySelector('nav a[href^="#"]'); if (!a) return false;
        a.click(); return document.documentElement.scrollWidth <= window.innerWidth + 1;
      }));
    }
  } else if (vpName === "mobile" && project === "spawn") {
    await step("mobile-drawer-open-close", () => page.goto(`${cfg.url}/#/fleet`, 500), async () => {
      const opened = await page.evalJs(() => { const b = document.querySelector("button[aria-label='打开侧边导航']"); if (!b) return false; b.click(); return true; });
      if (!opened) return false;
      await sleep(220);
      const hasNav = await page.evalJs(() => Boolean(document.querySelector("[aria-label='侧边导航栏'], aside[role='dialog']")));
      await page.send("Input.dispatchKeyEvent", { type: "rawKeyDown", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 });
      await page.send("Input.dispatchKeyEvent", { type: "keyUp", key: "Escape", code: "Escape", windowsVirtualKeyCode: 27, nativeVirtualKeyCode: 27 });
      await sleep(220);
      const closed = await page.evalJs(() => !document.querySelector("[aria-label='侧边导航栏'], aside[role='dialog']"));
      return hasNav && closed;
    });
  }
  return drills;
}

async function runProject(browser, project, l15, opts) {
  const cfg = projectConfig(project, opts), cookies = loadEvalCookies(project, cfg.url), views = [], l2Drills = [];
  if (opts.screenshots) fs.mkdirSync(opts.screenshots, { recursive: true });
  for (const vp of VIEWPORTS) {
    const routes = vp.routesOnly ? cfg.routes.filter((r) => vp.routesOnly.includes(r.id)) : cfg.routes;
    if (!routes.length) continue;
    const page = await browser.newPage(vp, cfg.initJs, cookies, project);
    try {
      for (const r of routes) {
        const url = `${r.base || cfg.url}${r.path}`;
        const capture = async (viewId) => {
          const res = evaluateViewL1(viewId, vp.name, await page.evalJs(domProbeFn, vp.mobile), [...page.errors], [...page.httpErrors]);
          const slug = `${safeSlug(project)}__${safeSlug(viewId)}`;
          if (opts.screenshots) await page.screenshot(path.join(opts.screenshots, `${slug}.png`));
          if (opts.xray) {
            const xray = await page.evalJs(xrayProbeFn, vp.mobile);
            res.xray = xray;
            if (opts.screenshots) fs.writeFileSync(path.join(opts.screenshots, `${slug}.xray.json`), `${JSON.stringify(xray, null, 2)}\n`, "utf8");
          }
          views.push(res);
        };
        await page.goto(url);
        await capture(`${r.id}:${vp.name}`);
        if (vp.name === "desktop" && (r.dark || r.light)) {
          const alt = r.dark ? "dark" : "light";
          try {
            page.clearErrors();
            await page.setTheme(alt);
            await capture(`${r.id}-${alt}:${vp.name}`);
          } finally { await page.setTheme(project === "pa" ? null : (r.dark ? "light" : "dark")).catch(() => {}); }
        }
      }
      if (opts.l2) l2Drills.push(...await runL2Drills(page, project, cfg, vp.name));
    } finally { await page.close(); }
  }
  const l2 = opts.l2 ? { l2_chaos_pass: l2Drills.length > 0 && l2Drills.every((d) => d.ok), drills: l2Drills } : null;
  return { summary: aggregateProject(project, cfg.url, views, l15, { l2 }), views, l2 };
}

async function main() {
  let opts;
  try { opts = parseArgs(process.argv.slice(2)); } catch (e) { process.stderr.write(`ui-eval: ${e.message}\n`); process.exit(2); }
  if (opts.help) { process.stdout.write(HELP); process.exit(0); }
  const l15Raw = opts.l15 ? JSON.parse(fs.readFileSync(opts.l15, "utf8")) : {};
  const l15Map = l15Raw.projects && typeof l15Raw.projects === "object" ? l15Raw.projects : l15Raw;
  const browser = await launchBrowser(), projects = [], details = {}, l2Report = {};
  try {
    for (const p of opts.projects) {
      const res = await runProject(browser, p, l15Map[p] ?? null, opts);
      projects.push(res.summary); details[p] = res.views; if (res.l2) l2Report[p] = res.l2;
    }
  } finally { await browser.close(); }
  const snapshot = { generated_at_ms: Date.now(), evaluator_version: EVALUATOR_VERSION, projects }, payload = `${JSON.stringify(snapshot, null, 2)}\n`;
  if (opts.out) fs.writeFileSync(opts.out, payload, "utf8");
  if (opts.details) fs.writeFileSync(opts.details, `${JSON.stringify({ generated_at_ms: snapshot.generated_at_ms, evaluator_version: EVALUATOR_VERSION, details, ...(opts.l2 ? { l2: l2Report } : {}) }, null, 2)}\n`, "utf8");
  if (opts.push) {
    const token = resolvePushToken();
    if (!token) throw new Error("--push requires SPAWN_UI_EVAL_TOKEN, SPAWN_UI_EVAL_TOKEN_FILE, or SPAWN_GRAFT_MONITOR_TOKEN_FILE");
    const res = await fetch(`${opts.push}/api/grading/ui-eval`, { method: "POST", headers: { "Content-Type": "application/json", "User-Agent": "spawn-ui-eval/2.0", Authorization: `Bearer ${token}` }, body: payload, signal: AbortSignal.timeout(15_000) });
    if (!res.ok) throw new Error(`push failed: HTTP ${res.status} ${(await res.text()).slice(0, 200)}`);
  }
  process.stdout.write(payload);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch((e) => { process.stderr.write(`ui-eval: ${scrubSecrets(e?.message ?? String(e))}\n`); process.exit(1); });
}
