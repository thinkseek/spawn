#!/usr/bin/env node
// Cross-project Web & UI Evaluation Runner (Anti-Inflation Ratchet v2).
// Pure Node 22+ built-ins + raw CDP WebSocket; zero npm dependencies.

import { execFileSync, spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const EVALUATOR_VERSION = "ui-eval-v2-ratchet";
const ALL_PROJECTS = ["spawn", "pa", "creator", "graft", "chenllm.com"];
const VIEWPORTS = [
  { name: "desktop", width: 1440, height: 900, mobile: false, scale: 1 },
  { name: "mobile", width: 390, height: 844, mobile: true, scale: 2 },
];
const CHROME_ARGS = [
  "--headless=new", "--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check",
  "--disable-background-networking", "--disable-background-timer-throttling", "--disable-gpu",
  "--disable-dev-shm-usage", "--disable-default-apps", "--disable-extensions", "--mute-audio",
  "--hide-scrollbars", "--force-color-profile=srgb",
];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const redactUrl = (raw) => { try { const u = new URL(raw); return `${u.origin}${u.pathname}`; } catch { return String(raw).split(/[?#]/)[0]; } };
const clamp = (n, lo, hi) => Math.max(lo, Math.min(hi, Math.round(Number(n) || 0)));
const CONFIGURED_SECRETS = [
  process.env.SPAWN_EVAL_TOKEN, process.env.SPAWN_SERVE_TOKEN,
  process.env.PA_EVAL_TOKEN, process.env.SPAWN_UI_EVAL_TOKEN,
].map((v) => v?.trim()).filter((v) => v && v.length >= 4);
const scrubSecrets = (s) => CONFIGURED_SECRETS.reduce((acc, tok) => acc.split(tok).join("[REDACTED]"), String(s ?? ""));
const HELP = `Usage: node scripts/ui-eval.mjs [options]
  --projects <list>     Comma-separated projects (default: ${ALL_PROJECTS.join(",")})
  --out <path.json>     Write exact UiEvalSnapshot JSON to file
  --details <path.json> Write full per-view L1 findings JSON to file
  --l15 <path.json>     Overlay cross-family L1.5 axes/evidence JSON
  --push <base_url>     POST UiEvalSnapshot to <base_url>/api/grading/ui-eval
  -h, --help            Show this help and exit 0
Env: SPAWN_EVAL_URL, SPAWN_EVAL_TOKEN|SPAWN_SERVE_TOKEN, PA_EVAL_URL, PA_EVAL_TOKEN,
  CREATOR_EVAL_URL, GRAFT_EVAL_URL, CHENLLM_EVAL_URL, CHROMIUM_BIN|CHROME_PATH,
  SPAWN_UI_EVAL_TOKEN|SPAWN_UI_EVAL_TOKEN_FILE|SPAWN_GRAFT_MONITOR_TOKEN_FILE.
`;

function parseArgs(argv) {
  const opts = { projects: [...ALL_PROJECTS], out: null, details: null, l15: null, push: null, help: false };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a === "-h" || a === "--help") return { ...opts, help: true };
    const next = () => { if (!argv[i + 1]) throw new Error(`${a} requires a value`); return argv[++i]; };
    if (a === "--projects") opts.projects = next().split(",").map((s) => s.trim()).filter(Boolean);
    else if (a === "--out") opts.out = next();
    else if (a === "--details") opts.details = next();
    else if (a === "--l15") opts.l15 = next();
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
  return process.env.SPAWN_UI_EVAL_TOKEN?.trim() || readFile(process.env.SPAWN_UI_EVAL_TOKEN_FILE) || readFile(process.env.SPAWN_GRAFT_MONITOR_TOKEN_FILE) || null;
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
  const child = spawn(findChrome(), args, {
    stdio: ["ignore", "ignore", "pipe"],
    detached,
    env: { ...process.env, TMPDIR: runTmp, TEMP: runTmp, TMP: runTmp },
  });
  let stderr = ""; child.stderr.on("data", (d) => { stderr = (stderr + d).slice(-2000); });
  const signalGroup = (sig) => {
    if (!child.pid) return;
    try { process.kill(detached ? -child.pid : child.pid, sig); } catch { /* gone */ }
    try { child.kill(sig); } catch { /* gone */ }
  };
  const groupAlive = () => {
    if (!child.pid || !detached) return child.exitCode === null;
    try { process.kill(-child.pid, 0); return true; } catch (e) { return e?.code === "EPERM"; }
  };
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
      try {
        fs.rmSync(runTmp, { recursive: true, force: true });
        if (!fs.existsSync(runTmp)) return;
      } catch (e) { lastErr = e; }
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
    async newPage(vp, initJs = "") {
      const { targetId } = await conn.send("Target.createTarget", { url: "about:blank" });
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
      const clsInit = `window.__uiEvalCls=0;try{new PerformanceObserver(l=>{for(const e of l.getEntries())if(!e.hadRecentInput)window.__uiEvalCls+=e.value||0;}).observe({type:"layout-shift",buffered:true});}catch{}`;
      await send("Page.addScriptToEvaluateOnNewDocument", { source: `${clsInit}\n${initJs}` });
      await send("Emulation.setDeviceMetricsOverride", { width: vp.width, height: vp.height, deviceScaleFactor: vp.scale, mobile: vp.mobile, screenWidth: vp.width, screenHeight: vp.height });
      await send("Emulation.setTouchEmulationEnabled", { enabled: vp.mobile, maxTouchPoints: vp.mobile ? 5 : 1 });
      const evalJs = async (fn, ...a) => {
        const r = await send("Runtime.evaluate", { expression: typeof fn === "function" ? `(${fn})(...${JSON.stringify(a)})` : fn, awaitPromise: true, returnByValue: true });
        if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text ?? "eval error");
        return r.result?.value;
      };
      return {
        errors, httpErrors, evalJs,
        async goto(url, waitMs = 1200) {
          errors.length = 0; httpErrors.length = 0;
          const nextDoc = docKey(url);
          if (currentDoc && nextDoc === currentDoc) {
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
          await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: t }] });
          await evalJs((m) => { document.documentElement.classList.toggle("dark", m === "dark"); document.documentElement.setAttribute("data-theme", m); }, t);
          await sleep(220);
        },
        async close() { off(); try { await conn.send("Target.closeTarget", { targetId }); } catch { /* gone */ } },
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
  const cv = document.createElement("canvas"); cv.width = 1; cv.height = 1;
  const ctx = cv.getContext("2d", { willReadFrequently: true });
  const toRgba = (s) => {
    if (!s || s === "transparent" || s === "none") return [0, 0, 0, 0];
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
  const gp = (s, k) => (s.getPropertyValue(k) || s[k] || "").trim(), ds = getComputedStyle(document.documentElement), bs = getComputedStyle(document.body);
  const clipped = [], escaped = [], codeOverflow = [], codeTaBad = [], truncNoTitle = [], occluded = [];
  for (const el of document.querySelectorAll("main, section, article, [role=region], div")) {
    if (!vis(el) || el.closest("svg, canvas, .overflow-x-auto, [data-mindmap-root], [data-spine-scroll-shell], [data-allow-x-scroll], .tabs, .xterm")) continue;
    const s = getComputedStyle(el);
    if (s.textOverflow !== "ellipsis" && (s.overflowX === "hidden" || s.overflowX === "clip") && el.clientWidth >= 80 && el.scrollWidth > el.clientWidth + 3) clipped.push(`${el.tagName.toLowerCase()}:${el.scrollWidth}>${el.clientWidth}`);
  }
  const cards = [...document.querySelectorAll("[class*='rounded-2xl'], [class*='rounded-card'], .card, .repo-card, article")].filter((c) => { const r = c.getBoundingClientRect(); return vis(c) && r.width >= 100 && r.height >= 24; });
  for (const c of cards) {
    const cr = c.getBoundingClientRect();
    if (!["auto", "scroll", "hidden", "clip"].includes(getComputedStyle(c).overflowX)) {
      for (const ch of c.querySelectorAll("table, pre, code, aside, section, dl, p, button, a")) {
        if (!ch.closest(".overflow-x-auto, pre") && vis(ch) && ch.getBoundingClientRect().right > cr.right + 3) escaped.push(`${ch.tagName.toLowerCase()}+${Math.round(ch.getBoundingClientRect().right - cr.right)}px`);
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
  for (const el of document.querySelectorAll("code, pre, .mono")) {
    if (!vis(el)) continue;
    const ta = gp(getComputedStyle(el), "text-autospace");
    if (ta && ta !== "no-autospace") codeTaBad.push(`${el.tagName.toLowerCase()}:${ta}`);
    if (el.tagName === "CODE" && !el.closest("pre") && el.parentElement && el.getBoundingClientRect().right > el.parentElement.getBoundingClientRect().right + 3) codeOverflow.push((el.textContent || "").trim().slice(0, 24));
  }
  for (const el of document.querySelectorAll(".truncate, [class*='truncate']")) {
    if (vis(el) && el.getBoundingClientRect().width > 4 && el.scrollWidth > el.clientWidth + 2 && !el.getAttribute("title") && !el.closest("[title]")) truncNoTitle.push((el.textContent || "").trim().slice(0, 28));
  }
  const hiddenNav = isMobile ? [...document.querySelectorAll("nav a")].filter((a) => { for (let c = a; c && c.nodeType === 1 && c.tagName !== "BODY"; c = c.parentElement) if (getComputedStyle(c).display === "none") return true; return false; }).length : 0;
  const hasMenu = Boolean([...document.querySelectorAll("button[aria-expanded], button[aria-controls], button[aria-label*='menu' i], button[aria-label*='菜单'], button[aria-label*='导航'], [data-mobile-menu], details > summary, .menu-toggle, .hamburger")].find(vis));
  const h1Conflict = [...document.querySelectorAll("h1")].filter((h) => vis(h) && getComputedStyle(h).whiteSpace === "nowrap").map((h) => (h.textContent || "").trim().slice(0, 24));
  const wideProse = [...document.querySelectorAll("main p, article p, .md p")].filter((p) => {
    if (!vis(p) || (p.textContent || "").trim().length < 90) return false;
    const cs = getComputedStyle(p); ctx.font = cs.font;
    return p.getBoundingClientRect().width / (ctx.measureText("0").width || (parseFloat(cs.fontSize) || 15) * 0.55) > 70;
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
  const touchVeto = [], touchWarn = [];
  if (isMobile) {
    for (const el of document.querySelectorAll("button, a, [role=button]")) {
      if (!vis(el) || el.closest(".sr-only")) continue;
      const r = el.getBoundingClientRect(), lbl = (el.innerText || el.getAttribute("aria-label") || "").trim().slice(0, 18);
      if (r.height <= 0 || !lbl || !el.matches("button, [role=button], nav a, header a, .btn, [class*='btn']")) continue;
      const inZoomNode = Boolean(el.closest("[data-mindmap-node]"));
      const warnH = inZoomNode ? el.offsetHeight : r.height;
      if (r.height < 28 || r.width < 28) touchVeto.push(`${lbl}(${Math.round(r.width)}x${Math.round(r.height)}px)`);
      else if (warnH < 44) touchWarn.push(`${lbl}(${Math.round(warnH)}px)`);
    }
  }
  let cls = Number(window.__uiEvalCls || 0);
  try { cls = Math.max(cls, (performance.getEntriesByType("layout-shift") || []).filter((e) => !e.hadRecentInput).reduce((s, e) => s + (e.value || 0), 0)); } catch { /* ignore */ }
  const txt = (document.body?.innerText || "").trim();
  const leaks = [/```pa-card/, /pa-card\s*\{/, /\bHTTP\s+404\b/i, /API endpoint not found/i, /Invalid .* response/, /Something went wrong/i, /\bNaN\b/, /AbortError/, /MiniMonitor/].filter((re) => re.test(txt)).map(String);
  return {
    rootOverflow: document.documentElement.scrollWidth > window.innerWidth + 1 || document.body.scrollWidth > window.innerWidth + 1,
    clipped: clipped.slice(0, 5), escaped: escaped.slice(0, 5), occluded: occluded.slice(0, 5),
    codeOverflow: codeOverflow.slice(0, 5), truncNoTitle: truncNoTitle.slice(0, 5), mobileNavDrop: isMobile && hiddenNav > 0 && !hasMenu,
    autospaceDoc: gp(ds, "text-autospace"), autospaceBody: gp(bs, "text-autospace"), fontSynthWeight: gp(ds, "font-synthesis-weight"),
    codeTaBad: codeTaBad.slice(0, 5), h1Conflict: h1Conflict.slice(0, 3), wideProse, brokenImages, cls: Number(cls.toFixed(4)),
    contrastVeto: contrastVeto.slice(0, 6), contrastWarn: contrastWarn.slice(0, 6), touchVeto: touchVeto.slice(0, 6), touchWarn: touchWarn.slice(0, 6), leaks, textLen: txt.length,
  };
}

function evaluateViewL1(view, vpName, d, errors, httpErrors) {
  const vetos = [], warns = [];
  let pass = 0;
  const rules = [
    ["veto", "root_overflow", d.rootOverflow, "scrollWidth > innerWidth"], ["veto", "card_escape", d.escaped.length > 0, d.escaped.join(", ")],
    ["veto", "clipped_container", d.clipped.length > 0, d.clipped.join(", ")], ["veto", "code_overflow", d.codeOverflow.length > 0, d.codeOverflow.join(", ")],
    ["veto", "overlay_occlusion", d.occluded.length > 0, d.occluded.join(", ")], ["veto", "mobile_nav_drop", d.mobileNavDrop, "nav links hidden at 390px without menu trigger"],
    ["veto", "text_autospace_doc", d.autospaceDoc !== "normal" || (d.autospaceBody && d.autospaceBody !== "normal"), `html=${d.autospaceDoc || "unset"}`],
    ["veto", "code_autospace_bad", d.codeTaBad.length > 0, d.codeTaBad.join(", ")], ["veto", "font_synthesis_weight", d.fontSynthWeight !== "none", `weight=${d.fontSynthWeight || "unset"}`],
    ["veto", "contrast_below_3", d.contrastVeto.length > 0, d.contrastVeto.join(", ")], ["veto", "broken_image", d.brokenImages > 0, `${d.brokenImages} broken img`],
    ["veto", "touch_target_below_28", d.touchVeto.length > 0, d.touchVeto.join(", ")], ["veto", "console_or_page_error", errors.length > 0, errors.slice(0, 2).join(" | ")],
    ["veto", "http_error", httpErrors.length > 0, httpErrors.slice(0, 2).join(" | ")], ["veto", "raw_jargon_or_protocol_leak", d.leaks.length > 0, d.leaks.join(", ")],
    ["warn", "truncated_no_title", d.truncNoTitle.length > 0, d.truncNoTitle.join(", ")], ["warn", "heading_wrap_conflict", d.h1Conflict.length > 0, d.h1Conflict.join(", ")],
    ["warn", "wide_prose", d.wideProse > 0, `${d.wideProse} paragraph(s) >70ch`], ["warn", "cls_high", d.cls > 0.05, `CLS=${d.cls}`],
    ["warn", "contrast_below_4_5", d.contrastWarn.length > 0, d.contrastWarn.join(", ")], ["warn", "touch_target_below_44", d.touchWarn.length > 0, d.touchWarn.join(", ")],
  ];
  for (const [sev, code, failed, detail] of rules) { if (failed) (sev === "veto" ? vetos : warns).push({ code, view, detail }); else pass += 1; }
  return { view, viewport: vpName, vetos, warns, pass, metrics: d, errors, httpErrors };
}

function projectConfig(name) {
  const clean = (u) => u.replace(/\/+$/, ""), spawnTok = (process.env.SPAWN_EVAL_TOKEN || process.env.SPAWN_SERVE_TOKEN || "").trim(), paTok = (process.env.PA_EVAL_TOKEN || "").trim();
  return {
    spawn: { url: clean(process.env.SPAWN_EVAL_URL || "https://spawn.chenllm.com"), initJs: `try{localStorage.setItem("spawn.locale","zh");${spawnTok ? `localStorage.setItem("spawn.serve.token",${JSON.stringify(spawnTok)});` : ""}}catch{}`, routes: ["fleet", "agents", "missions", "graft", "hardware", "cost", "grading", "features", "settings"].map((id) => ({ id, path: `/#/${id}`, dark: id === "fleet" })) },
    pa: { url: clean(process.env.PA_EVAL_URL || "https://pa.chenllm.com"), initJs: "", routes: [{ id: "home", path: paTok ? `/#k=${encodeURIComponent(paTok)}` : "/", dark: true }] },
    creator: { url: clean(process.env.CREATOR_EVAL_URL || "https://creator.chenllm.com"), initJs: "", routes: [{ id: "gallery", path: "/" }, { id: "blind-empty", path: "/p/b/" }] },
    graft: { url: clean(process.env.GRAFT_EVAL_URL || "https://graft.chenllm.com"), initJs: "", routes: [{ id: "repos", path: "/", light: true }] },
    "chenllm.com": { url: clean(process.env.CHENLLM_EVAL_URL || "https://chenllm.com"), initJs: "", routes: [{ id: "home", path: "/" }] },
  }[name];
}

function resolveCommit(targetUrl) {
  if (process.env.UI_EVAL_COMMIT?.trim()) return process.env.UI_EVAL_COMMIT.trim();
  if (/^https?:\/\/(127\.0\.0\.1|localhost)(:|\/|$)/.test(targetUrl)) { try { return execFileSync("git", ["rev-parse", "--short=12", "HEAD"], { encoding: "utf8", stdio: ["ignore", "pipe", "ignore"] }).trim(); } catch { /* ignore */ } }
  return "live";
}

function aggregateProject(project, targetUrl, views, l15) {
  const allV = views.flatMap((v) => v.vetos), allW = views.flatMap((v) => v.warns), has = (l, c) => l.some((x) => x.code === c);
  const mob = views.filter((v) => v.viewport === "mobile"), mobV = mob.flatMap((v) => v.vetos), mobW = mob.flatMap((v) => v.warns);
  const l1_counts = { veto: allV.length, warn: allW.length, pass: views.reduce((s, v) => s + v.pass, 0) };
  const l1_verdict = l1_counts.veto > 0 ? { kind: "Veto", redline: allV[0].code, view: allV[0].view } : l1_counts.warn > 0 ? { kind: "Warn", count: l1_counts.warn } : { kind: "Pass" };
  const axes = {
    hierarchy_signal: (views.every((v) => v.metrics.textLen > 40) && !has(allV, "console_or_page_error") && !has(allV, "http_error") ? 1 : 0) + (!has(allV, "raw_jargon_or_protocol_leak") && !has(allV, "overlay_occlusion") ? 1 : 0) + (!has(allW, "heading_wrap_conflict") && !has(allW, "truncated_no_title") ? 1 : 0),
    rhythm_optical: (!has(allV, "root_overflow") ? 1 : 0) + (!has(allV, "card_escape") && !has(allV, "clipped_container") && !has(allV, "code_overflow") ? 1 : 0) + (!has(allW, "wide_prose") && !has(allW, "cls_high") ? 1 : 0),
    feel_ergonomics: (!has(allV, "touch_target_below_28") ? 1 : 0) + (!has(allW, "touch_target_below_44") ? 1 : 0) + (!has(allV, "mobile_nav_drop") && !has(allV, "broken_image") ? 1 : 0),
    type_surface: (!has(allV, "text_autospace_doc") && !has(allV, "code_autospace_bad") && !has(allV, "font_synthesis_weight") ? 1 : 0) + (!has(allV, "contrast_below_3") ? 1 : 0) + (!has(allW, "contrast_below_4_5") ? 1 : 0),
    mobile_resilience: (mob.length > 0 && !has(mobV, "root_overflow") && !has(mobV, "mobile_nav_drop") ? 1 : 0) + (mob.length > 0 && !has(mobV, "card_escape") && !has(mobV, "clipped_container") && !has(mobV, "touch_target_below_28") ? 1 : 0) + (mob.length > 0 && !has(mobV, "console_or_page_error") && !has(mobV, "http_error") && !has(mobW, "touch_target_below_44") ? 1 : 0),
    benchmark_fit: 0,
  };
  if (l15?.axes) for (const k of Object.keys(axes)) if (l15.axes[k] !== undefined) axes[k] = clamp(l15.axes[k], 0, 5);
  const [ceiling_cap, ceiling_reason] = l1_counts.veto > 0 ? [49, "open_l1_veto"] : l1_counts.warn > 0 ? [69, "open_l1_warn"]
    : !l15?.l15_ab_win_or_tie ? [74, "no_l15_benchmark_ab"] : !l15?.l2_chaos_pass ? [79, "no_l2_chaos_pass"]
    : !l15?.l3_telemetry_pass ? [84, "no_l3_telemetry"] : [94, "full_l1_to_l3_verified"];
  const score = Math.min(Math.round((Object.values(axes).reduce((a, b) => a + b, 0) / 30) * 94), ceiling_cap);
  const grade = score <= 39 ? { kind: "L0_Broken" } : score <= 59 ? { kind: "L1_Functional" } : score <= 74 ? { kind: "L2_Clear" } : score <= 84 ? { kind: "L3_Crafted" } : { kind: "L4_Signature" };
  const top_bottleneck = l1_counts.veto > 0 ? `${allV[0].code} @ ${allV[0].view}: ${allV[0].detail}` : l1_counts.warn > 0 ? `${allW[0].code} @ ${allW[0].view}: ${allW[0].detail}` : l15?.top_bottleneck || `capped by ${ceiling_reason}`;
  const next_upgrade = l1_counts.veto > 0 ? `fix ${l1_counts.veto} L1 veto(s) starting with ${allV[0].code}` : l1_counts.warn > 0 ? `clear ${l1_counts.warn} L1 warn(s) starting with ${allW[0].code}` : l15?.next_upgrade || (ceiling_reason === "no_l15_benchmark_ab" ? "run cross-family L1.5 blind A/B benchmark" : ceiling_reason === "no_l2_chaos_pass" ? "pass L2 5s comprehension & chaos drills" : ceiling_reason === "no_l3_telemetry" ? "wire L3 live friction telemetry" : "maintain L4 benchmark craft");
  return { project, target_url: targetUrl, evaluated_commit: resolveCommit(targetUrl), views_checked: views.length, l1_verdict, l1_counts, score, ceiling_cap, ceiling_reason, grade, axes, top_bottleneck, next_upgrade };
}

async function runProject(browser, project, l15) {
  const cfg = projectConfig(project), views = [];
  for (const vp of VIEWPORTS) {
    const page = await browser.newPage(vp, cfg.initJs);
    try {
      for (const r of cfg.routes) {
        await page.goto(`${cfg.url}${r.path}`);
        views.push(evaluateViewL1(`${r.id}:${vp.name}`, vp.name, await page.evalJs(domProbeFn, vp.mobile), [...page.errors], [...page.httpErrors]));
        if (vp.name === "desktop" && (r.dark || r.light)) {
          const alt = r.dark ? "dark" : "light";
          await page.setTheme(alt);
          views.push(evaluateViewL1(`${r.id}-${alt}:${vp.name}`, vp.name, await page.evalJs(domProbeFn, vp.mobile), [...page.errors], [...page.httpErrors]));
          await page.setTheme(r.dark ? "light" : "dark");
        }
      }
    } finally { await page.close(); }
  }
  return { summary: aggregateProject(project, cfg.url, views, l15), views };
}

async function main() {
  let opts;
  try { opts = parseArgs(process.argv.slice(2)); } catch (e) { process.stderr.write(`ui-eval: ${e.message}\n`); process.exit(2); }
  if (opts.help) { process.stdout.write(HELP); process.exit(0); }
  const l15Raw = opts.l15 ? JSON.parse(fs.readFileSync(opts.l15, "utf8")) : {};
  const l15Map = l15Raw.projects && typeof l15Raw.projects === "object" ? l15Raw.projects : l15Raw;
  const browser = await launchBrowser(), projects = [], details = {};
  try {
    for (const p of opts.projects) { const res = await runProject(browser, p, l15Map[p] ?? null); projects.push(res.summary); details[p] = res.views; }
  } finally { await browser.close(); }
  const snapshot = { generated_at_ms: Date.now(), evaluator_version: EVALUATOR_VERSION, projects }, payload = `${JSON.stringify(snapshot, null, 2)}\n`;
  if (opts.out) fs.writeFileSync(opts.out, payload, "utf8");
  if (opts.details) fs.writeFileSync(opts.details, `${JSON.stringify({ generated_at_ms: snapshot.generated_at_ms, evaluator_version: EVALUATOR_VERSION, details }, null, 2)}\n`, "utf8");
  if (opts.push) {
    const token = resolvePushToken();
    if (!token) throw new Error("--push requires SPAWN_UI_EVAL_TOKEN, SPAWN_UI_EVAL_TOKEN_FILE, or SPAWN_GRAFT_MONITOR_TOKEN_FILE");
    const res = await fetch(`${opts.push}/api/grading/ui-eval`, { method: "POST", headers: { "Content-Type": "application/json", "User-Agent": "spawn-ui-eval/2.0", Authorization: `Bearer ${token}` }, body: payload, signal: AbortSignal.timeout(15_000) });
    if (!res.ok) throw new Error(`push failed: HTTP ${res.status} ${(await res.text()).slice(0, 200)}`);
  }
  process.stdout.write(payload);
}

main().catch((e) => { process.stderr.write(`ui-eval: ${e?.message ?? String(e)}\n`); process.exit(1); });
