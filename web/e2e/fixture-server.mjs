// Fixture stand-in for `spawn serve` used by browser journeys (journeys.mjs).

import { createHash } from "node:crypto";
import { existsSync, readFileSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { extname, join, normalize, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

import { OBSERVE_EXT_ADDRESS, OBSERVE_SWITCH_SCENARIO, RAW_ARCHIVE_PLAINTEXT, READONLY_ERROR, SCENARIOS, answer } from "./fixtures.mjs";

const MIME = {
  ".html": "text/html; charset=utf-8", ".js": "text/javascript; charset=utf-8", ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8", ".svg": "image/svg+xml", ".png": "image/png", ".ico": "image/x-icon",
  ".json": "application/json", ".webmanifest": "application/manifest+json", ".woff2": "font/woff2", ".txt": "text/plain; charset=utf-8",
};
const KEPT_HEADERS = ["idempotency-key", "if-none-match", "content-type", "accept", "origin", "cache-control"];
const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const ATTACH_PROTOCOL = "spawn-terminal.v1";
const ATTACH_TICKET_KIND = "spawn-attach-ticket";
const ATTACH_TICKET_PREFIX = "spawn-attach-ticket-";

const safeDestroy = (socket) => { try { socket.destroy(); } catch { /* already gone */ } };
const isForbiddenAttach = (scenario, address) =>
  scenario === "observe-ext-403" || (scenario === OBSERVE_SWITCH_SCENARIO && address === OBSERVE_EXT_ADDRESS);

function readBody(request) {
  return new Promise((resolveBody) => {
    const chunks = [];
    request.on("data", (c) => chunks.push(c));
    request.on("end", () => resolveBody(Buffer.concat(chunks).toString("utf8")));
    request.on("error", () => resolveBody(""));
  });
}

function json(response, status, body, extra = {}) {
  const text = JSON.stringify(body);
  response.writeHead(status, { "Content-Type": "application/json", "Cache-Control": "no-store", "Content-Length": Buffer.byteLength(text), ...extra });
  response.end(text);
}

const wsAcceptKey = (key) => createHash("sha1").update(`${key}${WS_GUID}`).digest("base64");

function encodeWsFrame(opcode, payload) {
  const data = Buffer.isBuffer(payload) ? payload : Buffer.from(payload ?? "");
  const len = data.length;
  const header = Buffer.alloc(len < 126 ? 2 : len <= 0xffff ? 4 : 10);
  header[0] = 0x80 | (opcode & 0x0f);
  if (len < 126) header[1] = len;
  else if (len <= 0xffff) { header[1] = 126; header.writeUInt16BE(len, 2); }
  else { header[1] = 127; header.writeBigUInt64BE(BigInt(len), 2); }
  return Buffer.concat([header, data]);
}

function safeWsWrite(socket, frame) {
  if (socket.destroyed || socket.writableEnded) return;
  try { socket.write(frame); } catch { safeDestroy(socket); }
}

const wsSendText = (socket, text) => safeWsWrite(socket, encodeWsFrame(0x1, Buffer.from(text, "utf8")));
const wsSendBinary = (socket, bytes) => safeWsWrite(socket, encodeWsFrame(0x2, bytes));

function wsSendClose(socket, code, reason = "") {
  const reasonBytes = Buffer.from(reason, "utf8");
  const payload = Buffer.alloc(2 + reasonBytes.length);
  payload.writeUInt16BE(code, 0);
  reasonBytes.copy(payload, 2);
  safeWsWrite(socket, encodeWsFrame(0x8, payload));
}

function parseOneWsFrame(buffer) {
  if (buffer.length < 2) return null;
  const [first, second] = buffer;
  const [fin, opcode, masked] = [(first & 0x80) !== 0, first & 0x0f, (second & 0x80) !== 0];
  let [length, offset] = [second & 0x7f, 2];
  if (length === 126) { if (buffer.length < 4) return null; length = buffer.readUInt16BE(2); offset = 4; }
  else if (length === 127) { if (buffer.length < 10) return null; length = Number(buffer.readBigUInt64BE(2)); offset = 10; }
  let mask = null;
  if (masked) { if (buffer.length < offset + 4) return null; mask = buffer.subarray(offset, offset + 4); offset += 4; }
  if (buffer.length < offset + length) return null;
  const payload = Buffer.from(buffer.subarray(offset, offset + length));
  if (masked) for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i % 4];
  const closeCode = opcode === 0x8 && payload.length >= 2 ? payload.readUInt16BE(0) : null;
  const closeReason = closeCode !== null ? payload.subarray(2).toString("utf8") : "";
  return { frame: { fin, opcode, payload, closeCode, closeReason }, rest: buffer.subarray(offset + length) };
}

function attachWsReader(socket, handlers) {
  let pending = Buffer.alloc(0);
  let fragmentOpcode = null;
  let fragmentChunks = [];
  const dispatch = (op, data) => {
    if (op === 0x1) handlers.onText?.(data.toString("utf8"));
    else if (op === 0x2) handlers.onBinary?.(data);
  };
  socket.on("data", (chunk) => {
    pending = Buffer.concat([pending, chunk]);
    for (;;) {
      const parsed = parseOneWsFrame(pending);
      if (parsed === null) break;
      pending = parsed.rest;
      const { frame } = parsed;
      if (frame.opcode >= 0x8) {
        if (frame.opcode === 0x8) handlers.onClose?.(frame.closeCode, frame.closeReason);
        else if (frame.opcode === 0x9) safeWsWrite(socket, encodeWsFrame(0xa, frame.payload));
        continue;
      }
      if (frame.fin) {
        if (frame.opcode === 0x0 && fragmentOpcode !== null) {
          fragmentChunks.push(frame.payload);
          dispatch(fragmentOpcode, Buffer.concat(fragmentChunks));
          fragmentOpcode = null;
          fragmentChunks = [];
        } else {
          dispatch(frame.opcode, frame.payload);
        }
      } else if (frame.opcode !== 0x0) {
        fragmentOpcode = frame.opcode;
        fragmentChunks = [frame.payload];
      } else {
        fragmentChunks.push(frame.payload);
      }
    }
  });
}

function createAttachSimulator() {
  const [tickets, upgrades, sessions, frames, violations] = [[], [], [], [], []];
  const timers = new Set();
  const sockets = new Set();
  let [ticketSeq, sessionSeq] = [0, 0];

  const later = (fn, ms) => {
    const handle = setTimeout(() => {
      timers.delete(handle);
      try { fn(); } catch (error) { violations.push({ kind: "driver-threw", message: String(error) }); }
    }, ms);
    timers.add(handle);
    return handle;
  };

  const destroyLater = (socket, ms = 100) => later(() => safeDestroy(socket), ms);

  const policyClose = (socket, session, reason) => {
    session.serverCloseCode = 1008;
    wsSendClose(socket, 1008, reason);
    destroyLater(socket, 100);
  };

  const sendScriptedChunk = (socket, session, text, delayMs) => {
    const buf = Buffer.from(text, "utf8");
    later(() => {
      if (socket.destroyed) return;
      session.binaryChunks.push({ at: Date.now(), bytes: buf.length });
      session.pendingAck += buf.length;
      session.receivedBytes += buf.length;
      wsSendBinary(socket, buf);
    }, delayMs);
  };

  function mintTicket(address) {
    ticketSeq += 1;
    const nonce = createHash("sha1").update(`${address}:${ticketSeq}:${Date.now()}:${Math.random()}`).digest("hex").slice(0, 16);
    const record = { at: Date.now(), address, ticket: `fixture-ticket-452-${ticketSeq}-${nonce}`, used: false };
    tickets.push(record);
    return record;
  }

  function drainOldestSession(code = 1012, reason = "fixture: drain for restart") {
    const session = sessions.find((s) => s.serverCloseCode === null && s.clientCloseCode === null);
    if (!session) return null;
    session.serverCloseCode = code;
    session.closeReason = reason;
    session.closedAt = Date.now();
    wsSendClose(session.socket, code, reason);
    destroyLater(session.socket, 250);
    return session.id;
  }

  function reset() {
    for (const handle of timers) clearTimeout(handle);
    timers.clear();
    for (const socket of sockets) safeDestroy(socket);
    sockets.clear();
    for (const list of [tickets, upgrades, sessions, frames, violations]) list.length = 0;
    ticketSeq = 0;
    sessionSeq = 0;
  }

  function handleUpgrade(request, socket, _head, scenario) {
    socket.on("error", () => safeDestroy(socket));
    const url = new URL(request.url ?? "/", "http://fixture.invalid");
    const match = /^\/api\/agents\/([^/]+)\/attach$/.exec(url.pathname);
    const key = request.headers["sec-websocket-key"];
    const offered = String(request.headers["sec-websocket-protocol"] ?? "").split(",").map((p) => p.trim()).filter(Boolean);
    if (!match || !key) {
      socket.write("HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
      return safeDestroy(socket);
    }
    const address = decodeURIComponent(match[1]);
    const ticketProto = offered.find((p) => p.startsWith(ATTACH_TICKET_PREFIX)) ?? null;
    const ticket = ticketProto ? ticketProto.slice(ATTACH_TICKET_PREFIX.length) : null;
    const ticketRecord = ticket ? (tickets.find((e) => e.address === address && e.ticket === ticket) ?? null) : null;
    const forbidden = isForbiddenAttach(scenario, address);
    if (forbidden || ticketRecord === null || ticketRecord.used) {
      upgrades.push({
        at: Date.now(), path: url.pathname, address, offered, accepted: false,
        reason: forbidden ? "scenario-forbidden" : ticketRecord?.used ? "ticket-reused" : "bad-ticket",
      });
      socket.write("HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n");
      return safeDestroy(socket);
    }
    ticketRecord.used = true;
    socket.write(
      `HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${wsAcceptKey(key)}\r\nSec-WebSocket-Protocol: ${ATTACH_PROTOCOL}\r\n\r\n`,
    );
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));

    sessionSeq += 1;
    const session = {
      id: sessionSeq, at: Date.now(), address, ticket, offered, protocol: ATTACH_PROTOCOL, socket,
      pendingAck: 0, receivedBytes: 0, ackedBytes: 0, acks: [], clientFrames: [], binaryChunks: [],
      readySent: false, sizeSent: null, serverCloseCode: null, closeReason: null,
      clientCloseCode: null, clientCloseReason: "", closedAt: null,
    };
    sessions.push(session);
    upgrades.push({ at: session.at, path: url.pathname, address, offered, accepted: true, sessionId: session.id, protocol: ATTACH_PROTOCOL });

    attachWsReader(socket, {
      onText: (text) => {
        frames.push({ at: Date.now(), sessionId: session.id, text });
        session.clientFrames.push(text);
        let parsed = null;
        try { parsed = JSON.parse(text); } catch { parsed = null; }
        const validAck = parsed !== null && parsed.type === "ack" && typeof parsed.bytes === "number" && Number.isInteger(parsed.bytes) && parsed.bytes >= 1;
        if (!validAck) {
          violations.push({ sessionId: session.id, kind: "non-ack-text-frame", text });
          return policyClose(socket, session, "only {type:ack,bytes:n} frames are accepted");
        }
        if (parsed.bytes > session.pendingAck) {
          violations.push({ sessionId: session.id, kind: "over-ack", bytes: parsed.bytes, pending: session.pendingAck });
          return policyClose(socket, session, "ack bytes exceed pending output");
        }
        session.pendingAck -= parsed.bytes;
        session.ackedBytes += parsed.bytes;
        session.acks.push({ at: Date.now(), bytes: parsed.bytes });
      },
      onClose: (code, reason) => {
        session.clientCloseCode = code ?? null;
        session.clientCloseReason = reason ?? "";
        session.closedAt = session.closedAt ?? Date.now();
        if (session.serverCloseCode === null) wsSendClose(socket, code ?? 1000, reason ?? "");
        destroyLater(socket, 100);
      },
      onBinary: () => {
        violations.push({ sessionId: session.id, kind: "client-binary-frame" });
        session.serverCloseCode = 1008;
        wsSendClose(socket, 1008, "binary client frames are not accepted");
      },
    });

    later(() => {
      if (socket.destroyed) return;
      session.readySent = true;
      wsSendText(socket, JSON.stringify({ type: "ready", mode: "observe", address, cols: 160, rows: 32 }));
    }, 30);
    sendScriptedChunk(socket, session, "\x1b[32m● 观察终端 PR461\x1b[0m CJK-中文-MARKER-452\r\n\x1b[36mANSI-MARKER-452\x1b[0m\r\n", 180);
    later(() => {
      if (socket.destroyed) return;
      session.sizeSent = { cols: 160, rows: 32 };
      wsSendText(socket, JSON.stringify({ type: "size", cols: 160, rows: 32 }));
    }, 520);
    if (session.id >= 2) {
      sendScriptedChunk(socket, session, "\r\n\x1b[33mRECONNECT-SECOND-TICKET-OK 第二票-MARKER\x1b[0m\r\n", 760);
    }
  }

  return { tickets, upgrades, sessions, frames, violations, mintTicket, handleUpgrade, drainOldestSession, reset, close: reset };
}

export async function startFixtureServer({ dist, scenario = "remote-operator", port = 0, host = "127.0.0.1" } = {}) {
  const root = resolve(dist ?? fileURLToPath(new URL("../dist/", import.meta.url)));
  if (!existsSync(join(root, "index.html"))) throw new Error(`no built UI at ${root} (run pnpm --dir web run build)`);
  const state = { scenario, blocker: true, denseMap: false, latencyMs: 0, streamReady: true, n199Lost: false };
  const requests = [];
  const unhandled = [];
  const commandsByKey = new Map();
  let nextCommand = 7_000;
  const streams = new Set();
  const attach = createAttachSimulator();

  function handleWrite(request, response, path, raw) {
    let body = null;
    try { body = raw ? JSON.parse(raw) : null; } catch { return json(response, 400, { error: "the body is not JSON" }); }
    if (body === null || typeof body !== "object") return json(response, 400, { error: "the body is not an object" });
    if (state.scenario === "remote-readonly") return json(response, 403, { writable: false, error: READONLY_ERROR });
    const session = /^\/api\/(?:approvals|sessions)\/([^/]+)\//.exec(path)?.[1];
    if (body.probe === true) {
      if (path === "/api/master/message") return json(response, 200, { writable: true, session_id: "session_supervisor" });
      const mission = /^\/api\/missions\/(\d+)\/resume$/.exec(path)?.[1];
      if (mission) return json(response, 200, { writable: true, mission: Number(mission) });
      return json(response, 200, {
        writable: true, session_id: session ? decodeURIComponent(session) : null,
        actions: ["allow", "allow_always", "deny", "keys", "text"], max_text_bytes: 16_384,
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
    response.writeHead(200, { "Content-Type": "text/event-stream", "Cache-Control": "no-store", Connection: "keep-alive" });
    response.write("retry: 5000\n\n");
    if (state.streamReady) response.write(`event: ready\ndata: ${JSON.stringify({ latest_event_id: 90_500, replayed: 0 })}\n\n`);
    const keepalive = setInterval(() => response.write(": keepalive\n\n"), 15_000);
    const entry = { response, keepalive };
    streams.add(entry);
    request.on("close", () => { clearInterval(keepalive); streams.delete(entry); });
  }

  function serveStatic(response, path) {
    const clean = normalize(decodeURIComponent(path)).replace(/^([/\\])+/, "");
    let file = resolve(root, clean);
    if (!file.startsWith(root + sep) && file !== root) return json(response, 403, { error: "outside the UI" });
    if (!existsSync(file) || statSync(file).isDirectory()) file = join(root, "index.html");
    const body = readFileSync(file);
    response.writeHead(200, {
      "Content-Type": MIME[extname(file)] ?? "application/octet-stream",
      "Content-Length": body.length,
      "Cache-Control": file.includes(`${sep}assets${sep}`) ? "public, max-age=31536000, immutable" : "no-cache",
    });
    response.end(body);
  }

  const server = createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://fixture.invalid");
    const path = url.pathname;
    const raw = request.method === "POST" ? await readBody(request) : "";
    const headers = Object.fromEntries(KEPT_HEADERS.filter((n) => request.headers[n] !== undefined).map((n) => [n, request.headers[n]]));
    let body = null;
    if (raw) { try { body = JSON.parse(raw); } catch { body = raw; } }
    requests.push({ at: Date.now(), method: request.method, path, search: url.search, headers, body });

    if (!path.startsWith("/api/") && path !== "/api") return serveStatic(response, path);
    if (path === "/api/stream") return openStream(request, response);
    const ticketMatch = /^\/api\/agents\/([^/]+)\/attach-ticket$/.exec(path);
    if (request.method === "POST" && ticketMatch) {
      const addr = decodeURIComponent(ticketMatch[1]);
      if (isForbiddenAttach(state.scenario, addr)) {
        return json(response, 403, { error: "external terminal is not Spawn-managed; the observe ticket is forbidden", code: "attach_forbidden" });
      }
      const record = attach.mintTicket(addr);
      return json(response, 200, { ticket: record.ticket, subprotocol: ATTACH_PROTOCOL, protocol: ATTACH_TICKET_KIND, mode: "observe", expires_in_secs: 30 });
    }
    if (state.latencyMs > 0) await new Promise((wake) => setTimeout(wake, state.latencyMs));
    if (request.method === "POST") return handleWrite(request, response, path, raw);
    if (request.method !== "GET") return json(response, 405, { error: "method not allowed" });
    if (path === "/api/raw-sessions/segments/901/plaintext") {
      response.writeHead(200, { "Content-Type": "application/octet-stream", "Content-Length": RAW_ARCHIVE_PLAINTEXT.length, "Cache-Control": "no-store" });
      return response.end(RAW_ARCHIVE_PLAINTEXT);
    }
    const value = answer(state.scenario, url, state);
    if (value === undefined) {
      unhandled.push(`${request.method} ${path}${url.search}`);
      return json(response, 404, { error: `no fixture for ${path}` });
    }
    const text = JSON.stringify(value);
    const etag = `"${createHash("sha1").update(text).digest("hex").slice(0, 20)}"`;
    if (request.headers["if-none-match"] === etag) {
      response.writeHead(304, { ETag: etag, "Cache-Control": "no-cache" });
      return response.end();
    }
    response.writeHead(200, { "Content-Type": "application/json", "Content-Length": Buffer.byteLength(text), "Cache-Control": "no-cache", ETag: etag });
    response.end(text);
  });

  server.on("upgrade", (req, socket, head) => attach.handleUpgrade(req, socket, head, state.scenario));
  await new Promise((ready, fail) => { server.once("error", fail); server.listen(port, host, ready); });
  const address = server.address();
  return {
    origin: `http://${host}:${address.port}`, port: address.port, state, requests, unhandled, attach,
    setScenario(name) {
      if (!SCENARIOS.includes(name)) throw new Error(`no scenario ${name}`);
      Object.assign(state, { scenario: name, blocker: true, denseMap: false, latencyMs: 0, streamReady: true, n199Lost: false });
      this.clear();
    },
    clear() { requests.length = 0; unhandled.length = 0; commandsByKey.clear(); attach.reset(); },
    find(pattern, method = null) { return requests.filter((e) => pattern.test(e.path) && (method === null || e.method === method)); },
    async close() {
      for (const e of streams) { clearInterval(e.keepalive); e.response.destroy(); }
      streams.clear();
      attach.close();
      server.closeAllConnections?.();
      await new Promise((done) => server.close(() => done()));
    },
  };
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const args = process.argv.slice(2);
  const opt = (name, fb) => { const i = args.indexOf(`--${name}`); return i >= 0 && args[i + 1] ? args[i + 1] : fb; };
  const server = await startFixtureServer({ scenario: opt("scenario", "remote-operator"), port: Number(opt("port", "8788")), dist: opt("dist", undefined) });
  console.log(`${server.origin} (${server.state.scenario})`);
}
