// A stand-in for `spawn serve` that the browser journeys (journeys.mjs) run
// the built UI against: web/dist as the server serves it, every read the
// UI makes answered per scenario (fixtures.mjs), the writes answered as the
// server answers them (probe first, one command per idempotency key, 403
// for a viewer), and the live stream (`/api/stream`, SSE). Every request is
// recorded, so a journey asserts what the page asked for: how often it
// polls, what a cached switch re-reads, which key a write carried. A read
// no scenario answers is a 404 and listed in `unhandled`.
//
// Run alone to look at a scenario in a browser:
//   node web/e2e/fixture-server.mjs --scenario remote-operator --port 8788

import { createHash } from "node:crypto";
import { existsSync, readFileSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { extname, join, normalize, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

import { READONLY_ERROR, SCENARIOS, answer } from "./fixtures.mjs";

const MIME = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".ico": "image/x-icon",
  ".json": "application/json",
  ".webmanifest": "application/manifest+json",
  ".woff2": "font/woff2",
  ".txt": "text/plain; charset=utf-8",
};

/** The request headers a journey may assert on (never a credential). */
const KEPT_HEADERS = ["idempotency-key", "if-none-match", "content-type", "accept", "origin", "cache-control"];

function readBody(request) {
  return new Promise((resolveBody) => {
    const chunks = [];
    request.on("data", (chunk) => chunks.push(chunk));
    request.on("end", () => resolveBody(Buffer.concat(chunks).toString("utf8")));
    request.on("error", () => resolveBody(""));
  });
}

function json(response, status, body, extra = {}) {
  const text = JSON.stringify(body);
  response.writeHead(status, {
    "Content-Type": "application/json",
    "Cache-Control": "no-store",
    "Content-Length": Buffer.byteLength(text),
    ...extra,
  });
  response.end(text);
}

/** Start the server; `port: 0` takes a free one. */
export async function startFixtureServer({ dist, scenario = "remote-operator", port = 0, host = "127.0.0.1" } = {}) {
  const root = resolve(dist ?? fileURLToPath(new URL("../dist/", import.meta.url)));
  if (!existsSync(join(root, "index.html"))) throw new Error(`no built UI at ${root} (run pnpm --dir web run build)`);
  const state = {
    scenario,
    /** Mission 4's blocker banner on the Feature map. */
    blocker: true,
    /** Extra latency of every API read, as a slow cross-region link has. */
    latencyMs: 0,
    /** Whether the live stream says `ready`: without it no poll stretches
     * (stream.ts), so a journey sees each view's own polling interval. */
    streamReady: true,
    /** n199 silent for an hour: Home's answer is the degraded one. */
    n199Lost: false,
  };
  /** Every request, in order: {at, method, path, search, headers, body}. */
  const requests = [];
  /** API reads no scenario answers (a missing fixture, or a new read). */
  const unhandled = [];
  /** Each write's idempotency key and the command it made. */
  const commandsByKey = new Map();
  let nextCommand = 7_000;
  const streams = new Set();

  const writable = () => state.scenario !== "remote-readonly";

  async function handleWrite(request, response, path, raw) {
    let body = null;
    try {
      body = raw ? JSON.parse(raw) : null;
    } catch {
      return json(response, 400, { error: "the body is not JSON" });
    }
    if (body === null || typeof body !== "object") return json(response, 400, { error: "the body is not an object" });
    if (!writable()) return json(response, 403, { writable: false, error: READONLY_ERROR });
    const session = /^\/api\/(?:approvals|sessions)\/([^/]+)\//.exec(path)?.[1];
    if (body.probe === true) {
      if (path === "/api/master/message") return json(response, 200, { writable: true, session_id: "session_supervisor" });
      const mission = /^\/api\/missions\/(\d+)\/resume$/.exec(path)?.[1];
      if (mission) return json(response, 200, { writable: true, mission: Number(mission) });
      return json(response, 200, {
        writable: true,
        session_id: session ? decodeURIComponent(session) : null,
        actions: ["allow", "allow_always", "deny", "keys", "text"],
        max_text_bytes: 16_384,
      });
    }
    const key = typeof body.key === "string" ? body.key : null;
    const header = request.headers["idempotency-key"] ?? null;
    if (key === null) return json(response, 400, { error: "a write carries a key" });
    if (header !== null && header !== key) return json(response, 400, { error: "the Idempotency-Key header and the key differ" });
    const slot = `${path}\n${key}`;
    const replayed = commandsByKey.has(slot);
    const command = replayed ? commandsByKey.get(slot) : (nextCommand += 1);
    commandsByKey.set(slot, command);
    if (/^\/api\/approvals\/[^/]+\/act$/.test(path)) {
      return json(response, 202, { command_ids: [command], action: body.action ?? "text", replayed });
    }
    return json(response, 202, { command_id: command, replayed, woke: false });
  }

  function openStream(request, response) {
    response.writeHead(200, {
      "Content-Type": "text/event-stream",
      "Cache-Control": "no-store",
      Connection: "keep-alive",
    });
    response.write("retry: 5000\n\n");
    if (state.streamReady) {
      response.write(`event: ready\ndata: ${JSON.stringify({ latest_event_id: 90_500, replayed: 0 })}\n\n`);
    }
    const keepalive = setInterval(() => response.write(": keepalive\n\n"), 15_000);
    const entry = { response, keepalive };
    streams.add(entry);
    request.on("close", () => {
      clearInterval(keepalive);
      streams.delete(entry);
    });
  }

  function serveStatic(response, path) {
    const clean = normalize(decodeURIComponent(path)).replace(/^([/\\])+/, "");
    let file = resolve(root, clean);
    if (!file.startsWith(root + sep) && file !== root) return json(response, 403, { error: "outside the UI" });
    if (!existsSync(file) || statSync(file).isDirectory()) file = join(root, "index.html");
    const body = readFileSync(file);
    const type = MIME[extname(file)] ?? "application/octet-stream";
    const immutable = file.includes(`${sep}assets${sep}`);
    response.writeHead(200, {
      "Content-Type": type,
      "Content-Length": body.length,
      "Cache-Control": immutable ? "public, max-age=31536000, immutable" : "no-cache",
    });
    response.end(body);
  }

  const server = createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://fixture.invalid");
    const path = url.pathname;
    const raw = request.method === "POST" ? await readBody(request) : "";
    const headers = {};
    for (const name of KEPT_HEADERS) if (request.headers[name] !== undefined) headers[name] = request.headers[name];
    let body = null;
    if (raw) {
      try {
        body = JSON.parse(raw);
      } catch {
        body = raw;
      }
    }
    requests.push({ at: Date.now(), method: request.method, path, search: url.search, headers, body });
    if (!path.startsWith("/api/") && path !== "/api") return serveStatic(response, path);
    if (path === "/api/stream") return openStream(request, response);
    if (state.latencyMs > 0) await new Promise((wake) => setTimeout(wake, state.latencyMs));
    if (request.method === "POST") return handleWrite(request, response, path, raw);
    if (request.method !== "GET") return json(response, 405, { error: "method not allowed" });
    const value = answer(state.scenario, url, state);
    if (value === undefined) {
      unhandled.push(`${request.method} ${path}${url.search}`);
      return json(response, 404, { error: `no fixture for ${path}` });
    }
    // The server's validators: an unchanged answer is a 304 (validated.ts).
    const text = JSON.stringify(value);
    const etag = `"${createHash("sha1").update(text).digest("hex").slice(0, 20)}"`;
    if (request.headers["if-none-match"] === etag) {
      response.writeHead(304, { ETag: etag, "Cache-Control": "no-cache" });
      return response.end();
    }
    response.writeHead(200, {
      "Content-Type": "application/json",
      "Content-Length": Buffer.byteLength(text),
      "Cache-Control": "no-cache",
      ETag: etag,
    });
    response.end(text);
  });

  await new Promise((ready, fail) => {
    server.once("error", fail);
    server.listen(port, host, ready);
  });
  const address = server.address();
  const origin = `http://${host}:${address.port}`;
  return {
    origin,
    port: address.port,
    state,
    requests,
    unhandled,
    /** Switch scenario; what was recorded so far is dropped with it. */
    setScenario(name) {
      if (!SCENARIOS.includes(name)) throw new Error(`no scenario ${name}`);
      state.scenario = name;
      state.blocker = true;
      state.latencyMs = 0;
      state.streamReady = true;
      state.n199Lost = false;
      this.clear();
    },
    /** Forget the recorded requests (and the keys already used). */
    clear() {
      requests.length = 0;
      unhandled.length = 0;
      commandsByKey.clear();
    },
    /** The recorded requests whose path matches `pattern` (and method). */
    find(pattern, method = null) {
      return requests.filter((entry) => pattern.test(entry.path) && (method === null || entry.method === method));
    },
    async close() {
      for (const entry of streams) {
        clearInterval(entry.keepalive);
        entry.response.destroy();
      }
      streams.clear();
      server.closeAllConnections?.();
      await new Promise((done) => server.close(() => done()));
    },
  };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const option = (name, fallback) => {
    const at = args.indexOf(`--${name}`);
    return at >= 0 && args[at + 1] ? args[at + 1] : fallback;
  };
  const server = await startFixtureServer({
    scenario: option("scenario", "remote-operator"),
    port: Number(option("port", "8788")),
    dist: option("dist", undefined),
  });
  console.log(`fixture spawn serve (${server.state.scenario}) at ${server.origin}`);
}
