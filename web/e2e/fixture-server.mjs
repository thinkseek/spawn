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

import {
  READONLY_ERROR,
  SCENARIOS,
  answer,
  OBSERVE_EXT_ADDRESS,
  OBSERVE_SWITCH_SCENARIO,
} from "./fixtures.mjs";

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

// ---------------------------------------------------------------------------
// Scripted RFC6455 attach simulation for J-UI-09 (Issue #452 PR 2B,
// Track 2B / Umbrella #263). It mirrors crates/spawn-cli/src/serve/attach.rs
// just enough to drive the real @xterm/xterm observe client in Chrome:
// one-shot tickets, the `spawn-terminal.v1` subprotocol echo (the ticket
// protocol is offered but never echoed), ready/size text frames, raw binary
// PTY chunks, ack-only client frames with server pending_ack accounting,
// and a journey-triggered 1012 drain that exercises the controller's bounded
// reconnect to a second ticket/session.
// ---------------------------------------------------------------------------

const WS_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const ATTACH_PROTOCOL = "spawn-terminal.v1";
/** P2-2: the ticket response's `protocol` field names the ticket kind; the
 * WebSocket subprotocol offer stays `spawn-terminal.v1` (two-entry offer). */
const ATTACH_TICKET_KIND = "spawn-attach-ticket";
const ATTACH_TICKET_PREFIX = "spawn-attach-ticket-";

function wsAcceptKey(key) {
  return createHash("sha1").update(`${key}${WS_GUID}`).digest("base64");
}

/** Encode a server->client WebSocket frame (server frames are unmasked). */
function encodeWsFrame(opcode, payload) {
  const data = Buffer.isBuffer(payload) ? payload : Buffer.from(payload ?? "");
  const length = data.length;
  let header;
  if (length < 126) {
    header = Buffer.alloc(2);
    header[1] = length;
  } else if (length <= 0xffff) {
    header = Buffer.alloc(4);
    header[1] = 126;
    header.writeUInt16BE(length, 2);
  } else {
    header = Buffer.alloc(10);
    header[1] = 127;
    header.writeBigUInt64BE(BigInt(length), 2);
  }
  header[0] = 0x80 | (opcode & 0x0f); // FIN bit + opcode
  return Buffer.concat([header, data]);
}

/** Upgraded sockets are detached from the HTTP parser. A scripted frame can
 * be written just as the tab/browser peer vanishes (the last journey's
 * 520 ms `size` timer outlives its page close): the write then fails
 * asynchronously with EPIPE/ECONNRESET on the socket. Without an `error`
 * listener that becomes an uncaughtException and fails the whole `node --test`
 * file even though every journey passed. Observe and destroy instead. */
function guardUpgradeSocket(socket) {
  socket.on("error", () => {
    try {
      socket.destroy();
    } catch {
      // Already gone.
    }
  });
}

/** Write one encoded frame, swallowing both synchronous and async teardown
 * races (the socket's `error` listener owns the asynchronous EPIPE/RST). */
function safeWsWrite(socket, frame) {
  if (socket.destroyed || socket.writableEnded) return;
  try {
    socket.write(frame);
  } catch {
    try {
      socket.destroy();
    } catch {
      // Already gone.
    }
  }
}

function wsSendText(socket, text) {
  safeWsWrite(socket, encodeWsFrame(0x1, Buffer.from(text, "utf8")));
}

function wsSendBinary(socket, bytes) {
  safeWsWrite(socket, encodeWsFrame(0x2, bytes));
}

function wsSendClose(socket, code, reason = "") {
  const reasonBytes = Buffer.from(reason, "utf8");
  const payload = Buffer.alloc(2 + reasonBytes.length);
  payload.writeUInt16BE(code, 0);
  reasonBytes.copy(payload, 2);
  safeWsWrite(socket, encodeWsFrame(0x8, payload));
}

/** Parse one complete (possibly masked) frame from the front of `buffer`.
 * Returns `{ frame, rest }` or null when more bytes are needed. */
function parseOneWsFrame(buffer) {
  if (buffer.length < 2) return null;
  const first = buffer[0];
  const second = buffer[1];
  const fin = (first & 0x80) !== 0;
  const opcode = first & 0x0f;
  const masked = (second & 0x80) !== 0;
  let length = second & 0x7f;
  let offset = 2;
  if (length === 126) {
    if (buffer.length < 4) return null;
    length = buffer.readUInt16BE(2);
    offset = 4;
  } else if (length === 127) {
    if (buffer.length < 10) return null;
    length = Number(buffer.readBigUInt64BE(2));
    offset = 10;
  }
  let mask = null;
  if (masked) {
    if (buffer.length < offset + 4) return null;
    mask = buffer.subarray(offset, offset + 4);
    offset += 4;
  }
  if (buffer.length < offset + length) return null;
  const payload = Buffer.from(buffer.subarray(offset, offset + length));
  if (masked) {
    for (let i = 0; i < payload.length; i += 1) payload[i] ^= mask[i % 4];
  }
  let closeCode = null;
  let closeReason = "";
  if (opcode === 0x8 && payload.length >= 2) {
    closeCode = payload.readUInt16BE(0);
    closeReason = payload.subarray(2).toString("utf8");
  }
  return {
    frame: { fin, opcode, payload, closeCode, closeReason },
    rest: buffer.subarray(offset + length),
  };
}

/** Attach a minimal frame reader to an upgrade socket; reassembles
 * fragmented text/binary messages and answers pings with pongs. */
function attachWsReader(socket, handlers) {
  let pending = Buffer.alloc(0);
  let fragmentOpcode = null;
  let fragmentChunks = [];
  socket.on("data", (chunk) => {
    pending = Buffer.concat([pending, chunk]);
    for (;;) {
      const parsed = parseOneWsFrame(pending);
      if (parsed === null) break;
      pending = parsed.rest;
      const { frame } = parsed;
      if (frame.opcode >= 0x8) {
        if (frame.opcode === 0x8) handlers.onClose?.(frame.closeCode, frame.closeReason);
        else if (frame.opcode === 0x9) {
          try {
            socket.write(encodeWsFrame(0xa, frame.payload));
          } catch {
            // Socket gone; nothing to answer.
          }
        }
        // 0xA pong: ignore.
        continue;
      }
      if (frame.fin) {
        if (frame.opcode === 0x0 && fragmentOpcode !== null) {
          fragmentChunks.push(frame.payload);
          const full = Buffer.concat(fragmentChunks);
          dispatch(fragmentOpcode, full);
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
  function dispatch(opcode, payload) {
    if (opcode === 0x1) handlers.onText?.(payload.toString("utf8"));
    else if (opcode === 0x2) handlers.onBinary?.(payload);
  }
}

function createAttachSimulator() {
  /** Minted tickets: {at, address, ticket, used}. */
  const tickets = [];
  /** Every upgrade attempt (accepted or rejected). */
  const upgrades = [];
  /** One per accepted WebSocket session, in arrival order. */
  const sessions = [];
  /** Every client text frame across sessions (the ack-only contract). */
  const frames = [];
  /** Protocol/accounting violations the journey asserts stay empty. */
  const violations = [];
  const timers = new Set();
  const sockets = new Set();
  let ticketSeq = 0;
  let sessionSeq = 0;

  function later(fn, ms) {
    const handle = setTimeout(() => {
      timers.delete(handle);
      try {
        fn();
      } catch (error) {
        violations.push({ kind: "driver-threw", message: String(error) });
      }
    }, ms);
    timers.add(handle);
    return handle;
  }

  function mintTicket(address) {
    ticketSeq += 1;
    const nonce = createHash("sha1")
      .update(`${address}:${ticketSeq}:${Date.now()}:${Math.random()}`)
      .digest("hex")
      .slice(0, 16);
    const record = { at: Date.now(), address, ticket: `fixture-ticket-452-${ticketSeq}-${nonce}`, used: false };
    tickets.push(record);
    return record;
  }

  function findTicket(address, ticket) {
    return tickets.find((entry) => entry.address === address && entry.ticket === ticket) ?? null;
  }

  /** Journey-driven 1012 drain of the oldest still-open session (the first
   * observe session): the client classifies 1012 as a transient drain and
   * reconnects with a fresh ticket after the bounded backoff. */
  function drainOldestSession(code = 1012, reason = "fixture: drain for restart") {
    const session = sessions.find((entry) => entry.serverCloseCode === null && entry.clientCloseCode === null);
    if (!session) return null;
    const socket = session.socket;
    session.serverCloseCode = code;
    session.closeReason = reason;
    session.closedAt = Date.now();
    wsSendClose(socket, code, reason);
    later(() => {
      try {
        socket.destroy();
      } catch {
        // Already gone.
      }
    }, 250);
    return session.id;
  }

  function reset() {
    for (const handle of timers) clearTimeout(handle);
    timers.clear();
    for (const socket of sockets) {
      try {
        socket.destroy();
      } catch {
        // Best-effort teardown between journeys.
      }
    }
    sockets.clear();
    tickets.length = 0;
    upgrades.length = 0;
    sessions.length = 0;
    frames.length = 0;
    violations.length = 0;
    ticketSeq = 0;
    sessionSeq = 0;
  }

  function handleUpgrade(request, socket, _head, scenario) {
    // Every upgraded socket (accepted or rejected) gets an error observer so
    // a teardown-race EPIPE/RST never escapes as an uncaughtException.
    guardUpgradeSocket(socket);
    const url = new URL(request.url ?? "/", "http://fixture.invalid");
    const match = /^\/api\/agents\/([^/]+)\/attach$/.exec(url.pathname);
    const key = request.headers["sec-websocket-key"];
    const offered = String(request.headers["sec-websocket-protocol"] ?? "")
      .split(",")
      .map((part) => part.trim())
      .filter(Boolean);
    if (!match || !key) {
      socket.write("HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
      socket.destroy();
      return;
    }
    const address = decodeURIComponent(match[1]);
    const ticketProtocol = offered.find((protocol) => protocol.startsWith(ATTACH_TICKET_PREFIX)) ?? null;
    const ticket = ticketProtocol ? ticketProtocol.slice(ATTACH_TICKET_PREFIX.length) : null;
    const ticketRecord = ticket ? findTicket(address, ticket) : null;
    // J-UI-09c: in the two-agent switch scenario the external A address is
    // policy-forbidden (its ticket POST itself 403s), while B is live.
    const forbiddenScenario =
      scenario === "observe-ext-403" ||
      (scenario === OBSERVE_SWITCH_SCENARIO && address === OBSERVE_EXT_ADDRESS);
    if (forbiddenScenario || ticketRecord === null || ticketRecord.used) {
      // A policy/ticket rejection before the handshake: the browser's WS
      // construction fails and the attach controller never gets a session.
      upgrades.push({
        at: Date.now(),
        path: url.pathname,
        address,
        offered,
        accepted: false,
        reason: forbiddenScenario ? "scenario-forbidden" : ticketRecord?.used ? "ticket-reused" : "bad-ticket",
      });
      socket.write(
        "HTTP/1.1 403 Forbidden\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 0\r\n\r\n",
      );
      socket.destroy();
      return;
    }
    ticketRecord.used = true;

    socket.write(
      "HTTP/1.1 101 Switching Protocols\r\n" +
        "Upgrade: websocket\r\n" +
        "Connection: Upgrade\r\n" +
        `Sec-WebSocket-Accept: ${wsAcceptKey(key)}\r\n` +
        `Sec-WebSocket-Protocol: ${ATTACH_PROTOCOL}\r\n` +
        "\r\n",
    );
    sockets.add(socket);
    socket.on("close", () => sockets.delete(socket));

    sessionSeq += 1;
    const session = {
      id: sessionSeq,
      at: Date.now(),
      address,
      ticket,
      offered,
      protocol: ATTACH_PROTOCOL,
      socket,
      pendingAck: 0,
      receivedBytes: 0,
      ackedBytes: 0,
      acks: [],
      clientFrames: [],
      binaryChunks: [],
      readySent: false,
      sizeSent: null,
      serverCloseCode: null,
      closeReason: null,
      clientCloseCode: null,
      clientCloseReason: "",
      closedAt: null,
    };
    sessions.push(session);
    upgrades.push({
      at: session.at,
      path: url.pathname,
      address,
      offered,
      accepted: true,
      sessionId: session.id,
      protocol: ATTACH_PROTOCOL,
    });

    attachWsReader(socket, {
      onText: (text) => {
        frames.push({ at: Date.now(), sessionId: session.id, text });
        session.clientFrames.push(text);
        let parsed = null;
        try {
          parsed = JSON.parse(text);
        } catch {
          parsed = null;
        }
        const validAck =
          parsed !== null &&
          parsed.type === "ack" &&
          typeof parsed.bytes === "number" &&
          Number.isInteger(parsed.bytes) &&
          parsed.bytes >= 1;
        if (!validAck) {
          violations.push({ sessionId: session.id, kind: "non-ack-text-frame", text });
          session.serverCloseCode = 1008;
          wsSendClose(socket, 1008, "only {type:ack,bytes:n} frames are accepted");
          later(() => {
            try {
              socket.destroy();
            } catch {
              // Teardown race.
            }
          }, 100);
          return;
        }
        if (parsed.bytes > session.pendingAck) {
          violations.push({
            sessionId: session.id,
            kind: "over-ack",
            bytes: parsed.bytes,
            pending: session.pendingAck,
          });
          session.serverCloseCode = 1008;
          wsSendClose(socket, 1008, "ack bytes exceed pending output");
          later(() => {
            try {
              socket.destroy();
            } catch {
              // Teardown race.
            }
          }, 100);
          return;
        }
        session.pendingAck -= parsed.bytes;
        session.ackedBytes += parsed.bytes;
        session.acks.push({ at: Date.now(), bytes: parsed.bytes });
      },
      onClose: (code, reason) => {
        session.clientCloseCode = code ?? null;
        session.clientCloseReason = reason ?? "";
        session.closedAt = session.closedAt ?? Date.now();
        // Close-handshake discipline: when WE initiated the close (a journey
        // drain via drainOldestSession or a policy close above), the browser's
        // close frame is the RFC 6455 close ECHO of our own close frame.
        // Echoing it back would write a SECOND close control frame into a
        // peer already in the closing state; Chromium then logs
        // "Close received after close" (Network.webSocketFrameError) and
        // surfaces the edge to the page as code 1006 (abnormal), which makes
        // a scripted 1000 terminal-exit look like a transient drop and
        // triggers an unwanted auto-reconnect. For a client-initiated close
        // (the Snapshot/Live toggle unmounts the viewport with 1000) we still
        // answer with the echoed code so the handshake completes cleanly.
        if (session.serverCloseCode === null) {
          try {
            wsSendClose(socket, code ?? 1000, reason ?? "");
          } catch {
            // Socket already gone.
          }
        }
        later(() => {
          try {
            socket.destroy();
          } catch {
            // Teardown race.
          }
        }, 100);
      },
      onBinary: () => {
        violations.push({ sessionId: session.id, kind: "client-binary-frame" });
        session.serverCloseCode = 1008;
        try {
          wsSendClose(socket, 1008, "binary client frames are not accepted");
        } catch {
          // Socket gone.
        }
      },
    });

    // Scripted server output, on the same schedule every session so the
    // journey's condition waits line up with the protocol. R2 P1-4 fixes the
    // fixture grid at 160×32 so the width-mode geometry teeth (fit vs 1:1
    // 12px) run against a deterministic wide grid.
    later(() => {
      if (socket.destroyed) return;
      session.readySent = true;
      wsSendText(
        socket,
        JSON.stringify({ type: "ready", mode: "observe", address, cols: 160, rows: 32 }),
      );
    }, 30);

    const markerFirst = Buffer.from(
      "\x1b[32m● 观察终端 PR461\x1b[0m CJK-中文-MARKER-452\r\n" +
        "\x1b[36mANSI-MARKER-452\x1b[0m\r\n",
      "utf8",
    );
    later(() => {
      if (socket.destroyed) return;
      session.binaryChunks.push({ at: Date.now(), bytes: markerFirst.length });
      session.pendingAck += markerFirst.length;
      session.receivedBytes += markerFirst.length;
      wsSendBinary(socket, markerFirst);
    }, 180);

    later(() => {
      if (socket.destroyed) return;
      session.sizeSent = { cols: 160, rows: 32 };
      wsSendText(socket, JSON.stringify({ type: "size", cols: 160, rows: 32 }));
    }, 520);

    // Every session after the first is the reconnect that carries the
    // second-ticket marker the journey asserts on.
    if (session.id >= 2) {
      const markerReconnect = Buffer.from(
        "\r\n\x1b[33mRECONNECT-SECOND-TICKET-OK 第二票-MARKER\x1b[0m\r\n",
        "utf8",
      );
      later(() => {
        if (socket.destroyed) return;
        session.binaryChunks.push({ at: Date.now(), bytes: markerReconnect.length });
        session.pendingAck += markerReconnect.length;
        session.receivedBytes += markerReconnect.length;
        wsSendBinary(socket, markerReconnect);
      }, 760);
    }
  }

  return {
    tickets,
    upgrades,
    sessions,
    frames,
    violations,
    mintTicket,
    handleUpgrade,
    drainOldestSession,
    reset,
    close: reset,
  };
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
  /** J-UI-09 scripted attach-ticket + RFC6455 observe simulation. */
  const attach = createAttachSimulator();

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
    // J-UI-09 attach ticket minting must be intercepted before the generic
    // write handler (a ticket POST carries no idempotency `key`).
    const attachTicketMatch = /^\/api\/agents\/([^/]+)\/attach-ticket$/.exec(path);
    if (request.method === "POST" && attachTicketMatch) {
      const ticketAddress = decodeURIComponent(attachTicketMatch[1]);
      // J-UI-09c: in the two-agent switch scenario only the external A is
      // forbidden; B mints a normal ticket.
      const ticketForbidden =
        state.scenario === "observe-ext-403" ||
        (state.scenario === OBSERVE_SWITCH_SCENARIO && ticketAddress === OBSERVE_EXT_ADDRESS);
      if (ticketForbidden) {
        return json(response, 403, {
          error: "external terminal is not Spawn-managed; the observe ticket is forbidden",
          code: "attach_forbidden",
        });
      }
      const record = attach.mintTicket(ticketAddress);
      return json(response, 200, {
        ticket: record.ticket,
        subprotocol: ATTACH_PROTOCOL,
        // P2-2: the ticket envelope names the ticket protocol kind; the WS
        // subprotocol is the separate `spawn-terminal.v1` offer.
        protocol: ATTACH_TICKET_KIND,
        mode: "observe",
        expires_in_secs: 30,
      });
    }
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

  // J-UI-09: the observe WebSocket upgrade (/api/agents/<addr>/attach).
  server.on("upgrade", (request, socket, head) => {
    attach.handleUpgrade(request, socket, head, state.scenario);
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
    /** J-UI-09 attach simulation recorder/driver (tickets, sessions, frames). */
    attach,
    /** Switch scenario; what was recorded so far is dropped with it. */
    setScenario(name) {
      if (!SCENARIOS.includes(name)) throw new Error(`no scenario ${name}`);
      state.scenario = name;
      state.blocker = true;
      state.denseMap = false;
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
      attach.reset();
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
      attach.close();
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
