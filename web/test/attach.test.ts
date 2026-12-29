// S2C folded attach/terminal contract: route grammar, strict parsers, frame
// bounds, ack credit coalescing, FIFO writer, classification/backoff tables,
// scope gating, diagnostics, and a compact controller lifecycle harness.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  AckCreditTracker, AgentAttachController, AttachTicketHttpError, ATTACH_WS_PROTOCOL,
  ATTACH_MAX_ATTEMPTS, OrderedTerminalWriter, buildAckFrame, buildInputFrame, buildResizeFrame,
  clampAttachGrid, classifyCloseCode, classifyTicketError, classifyTicketStatus, effectiveAttachState,
  IDLE_ATTACH_STATE, attachSubprotocols, attachStreamPath, attachTicketPath, attachWebSocketUrl,
  diagnoseAttachFailure, parseAttachTicketResponse, parseAttachTextMessage, parseReadyMessage,
  parseSizeMessage, reconnectDelayMs, sanitizeAttachDetail, terminalMachine, utf8ByteLength,
  type AgentAttachPorts, type AttachConnectionState, type AttachTicketResponse,
  type AttachWebSocketLike,
} from "../src/agentAttach.ts";

import { isHoverOnlyMouseReport, TerminalInputWriter, TERMINAL_INPUT_BUFFER_MAX_BYTES } from "../src/terminalInput.ts";

const flush = (n = 12) => Array.from({ length: n }, () => Promise.resolve()).reduce((p) => p.then(() => undefined), Promise.resolve());

// ---- fakes ----------------------------------------------------------------
class FakeTimers {
  private id = 1; pending = new Map<number, () => void>();
  setTimer = (fn: () => void) => { const id = this.id++; this.pending.set(id, fn); return id; };
  clearTimer = (id: number) => { this.pending.delete(id); };
  async fireOnly() { const e = [...this.pending.entries()]; assert.equal(e.length, 1); const [id, fn] = e[0]; this.pending.delete(id); fn(); await flush(); }
}
class FakeWS implements AttachWebSocketLike {
  static instances: FakeWS[] = [];
  url: string; protocols: readonly string[];
  protocol = ""; readyState = 0; binaryType?: string; sent: string[] = [];
  closed: Array<{ code?: number; reason?: string }> = [];
  onopen: ((e?: unknown) => void) | null = null;
  onmessage: ((e: { data: unknown }) => void) | null = null;
  onclose: ((e: { code: number; reason?: string }) => void) | null = null;
  onerror: ((e?: unknown) => void) | null = null;
  constructor(url: string, protocols: readonly string[]) { this.url = url; this.protocols = protocols; FakeWS.instances.push(this); }
  send(d: string) { if (this.readyState !== 1) throw new Error("not open"); this.sent.push(d); }
  close(code?: number, reason?: string) {
    if (code !== undefined && code !== 1000 && !(Number.isInteger(code) && code >= 3000 && code <= 4999))
      throw new DOMException("bad code", "InvalidAccessError");
    this.closed.push({ code, reason }); this.readyState = 3;
  }
  open(p: string = ATTACH_WS_PROTOCOL) { this.protocol = p; this.readyState = 1; this.onopen?.(); }
  text(s: string) { this.onmessage?.({ data: s }); }
  closeWith(code: number, reason = "") { this.readyState = 3; this.onclose?.({ code, reason }); }
}
function harness(over: Partial<AgentAttachPorts> = {}) {
  FakeWS.instances = [];
  const timers = new FakeTimers();
  const states: AttachConnectionState[] = [];
  let unauth = 0, exited = 0;
  let vis: (() => void) | null = null;
  const hidden = { v: false };
  const tickets: string[] = [];
  const ports: AgentAttachPorts = {
    location: { protocol: "http:", host: "console.test" },
    mintTicket: async (address) => {
      tickets.push(address);
      return { ticket: `ticket-${tickets.length}`, subprotocol: ATTACH_WS_PROTOCOL, protocol: "spawn-attach-ticket", mode: "observe", expires_in_secs: 30 };
    },
    createWebSocket: (u, p) => new FakeWS(u, p),
    setTimer: timers.setTimer, clearTimer: timers.clearTimer, random: () => 0,
    isDocumentHidden: () => hidden.v,
    onVisibilityChange: (h) => { vis = h; return () => { vis = null; }; },
    onState: (s) => states.push(s), onReady: () => {}, onSize: () => {}, onBinary: () => {},
    onUnauthorized: () => { unauth++; }, onTerminalExited: () => { exited++; }, ...over,
  };
  const ctl = new AgentAttachController(ports);
  return { ctl, timers, states, tickets, hidden, get unauth() { return unauth; }, get exited() { return exited; }, get vis() { return vis; } };
}
async function startOpen(h: ReturnType<typeof harness>, addr = "t1") {
  h.ctl.start(addr); await flush();
  const ws = FakeWS.instances.at(-1)!; assert.ok(ws); ws.open(); return ws;
}
const ready = (a = "t1", c = 80, r = 24) => JSON.stringify({ type: "ready", mode: "observe", address: a, cols: c, rows: r });

// ---- pure: routes / grammar ---------------------------------------------
test("route/protocol grammar", () => {
  assert.equal(attachTicketPath("t1"), "/api/agents/t1/attach-ticket");
  assert.equal(attachStreamPath("t1"), "/api/agents/t1/attach");
  assert.equal(attachWebSocketUrl({ protocol: "http:", host: "c:8080" }, "t1"), "ws://c:8080/api/agents/t1/attach");
  assert.equal(attachWebSocketUrl({ protocol: "https:", host: "edge" }, "a-7"), "wss://edge/api/agents/a-7/attach");
  assert.deepEqual(attachSubprotocols("abc"), [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-abc"]);
  assert.throws(() => attachTicketPath("../etc"), /invalid terminal address/);
  assert.throws(() => attachStreamPath(""), /invalid terminal address/);
  assert.throws(() => attachSubprotocols(""), /non-empty/);
  assert.equal(utf8ByteLength("héllo"), 6);
});

test("ready/size parsers strict", () => {
  assert.deepEqual(parseReadyMessage({ type: "ready", mode: "interactive", address: "n199/tmux-p0", cols: 132, rows: 43 }),
    { type: "ready", mode: "interactive", address: "n199/tmux-p0", cols: 132, rows: 43 });
  for (const bad of [null, "ready", { type: "ready" }, { type: "ready", mode: "snapshot", address: "t", cols: 80, rows: 24 },
    { type: "ready", mode: "observe", address: "", cols: 80, rows: 24 }, { type: "ready", mode: "observe", address: "t", cols: 0, rows: 24 },
    { type: "ready", mode: "observe", address: "t", cols: 80.5, rows: 24 }, { type: "ready", mode: "observe", address: "t", cols: "80", rows: 24 }])
    assert.equal(parseReadyMessage(bad), null);
  assert.deepEqual(parseSizeMessage({ type: "size", cols: 100, rows: 30 }), { type: "size", cols: 100, rows: 30 });
  for (const bad of [{ type: "size", cols: 0, rows: 30 }, { type: "size", cols: 100, rows: 0 }, { type: "resize", cols: 100, rows: 30 }, { type: "size", cols: 1.2, rows: 30 }])
    assert.equal(parseSizeMessage(bad), null);
  assert.deepEqual(parseAttachTextMessage(ready()), { type: "ready", mode: "observe", address: "t1", cols: 80, rows: 24 });
  assert.deepEqual(parseReadyMessage({ type: "ready", mode: "observe", address: "t1", cols: 65535, rows: 65535 }), { type: "ready", mode: "observe", address: "t1", cols: 500, rows: 200 });
  assert.deepEqual(parseSizeMessage({ type: "size", cols: 65535, rows: 65535 }), { type: "size", cols: 500, rows: 200 });
  assert.equal(parseAttachTextMessage("not json{"), null);
  assert.equal(parseAttachTextMessage(JSON.stringify({ type: "ping" })), null);
});

test("frame builders and grid clamp bounds", () => {
  assert.deepEqual(buildAckFrame(64), { type: "ack", bytes: 64 });
  for (const bad of [0, -1, 1.5, NaN, "64"]) assert.throws(() => buildAckFrame(bad as number), /positive integer/);
  assert.deepEqual(buildInputFrame("x"), { type: "input", data: "x" });
  assert.deepEqual(buildResizeFrame(120, 40), { type: "resize", cols: 120, rows: 40 });
  assert.deepEqual(clampAttachGrid(10_000, 9999), { cols: 500, rows: 200 });
  assert.deepEqual(clampAttachGrid(1, 1), { cols: 2, rows: 2 });
  assert.throws(() => buildInputFrame("x".repeat(ATTACH_INPUT_MAX_UTF8_BYTES + 1)), /byte|large|max/i);
});

test("ticket parser exact Rust shape + RFC7230 token + fail-closed drift", () => {
  const good: AttachTicketResponse = { ticket: "0123456789abcdef0123456789abcdef", subprotocol: ATTACH_WS_PROTOCOL, protocol: "spawn-attach-ticket", mode: "observe", expires_in_secs: 30 };
  assert.deepEqual(parseAttachTicketResponse(good), good);
  assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: 0.5 }), null);
  const allowed = "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  assert.equal(parseAttachTicketResponse({ ...good, ticket: allowed })?.ticket, allowed);
  for (const t of ["a/b", "a=b", "a:b", "a;b", "a,b", "a?b", "a@b", "a(b)", "a[b]", "a{b}", 'a"b', "a\\b", "a b", "a\tb", "a\nb", "a\x00b", "aé b"])
    assert.equal(parseAttachTicketResponse({ ...good, ticket: t }), null, t);
  for (const ttl of [0, -1, 0.1, 1.5, NaN, Infinity, "30", null, undefined])
    assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: ttl as number }), null);
  for (const ttl of [1, 2, 30, 3600]) assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: ttl })?.expires_in_secs, ttl);
  const bad: unknown[] = [null, {}, { ...good, subprotocol: "spawn-terminal.v2" }, { ...good, protocol: "spawn-attach" },
    { ...good, mode: "snapshot" }, { ...good, mode: undefined }, { ...good, ticket: "" }];
  for (const b of bad) assert.equal(parseAttachTicketResponse(b), null);
  assert.ok(parseAttachTicketResponse({ ...good, extra: 1 }));
  assert.equal(parseAttachTicketResponse({ ...good, mode: "interactive" })?.mode, "interactive");
});

test("AckCreditTracker coalesces and never over-acks", () => {
  const t = new AckCreditTracker();
  assert.equal(t.collectAck(), null);
  t.receive(64); t.writeCompleted(64);
  assert.deepEqual(t.collectAck(), { type: "ack", bytes: 64 });
  assert.deepEqual(t.totals, { received: 64, acked: 64, framesSent: 1 });
  t.receive(100); t.receive(50); t.writeCompleted(100); t.writeCompleted(50);
  assert.deepEqual(t.collectAck(), { type: "ack", bytes: 150 });
  t.receive(100); t.writeCompleted(40);
  assert.deepEqual(t.collectAck(), { type: "ack", bytes: 40 });
  t.writeCompleted(60);
  assert.deepEqual(t.collectAck(), { type: "ack", bytes: 60 });
  const w = new AckCreditTracker(); w.receive(10); w.writeCompleted(100);
  assert.deepEqual(w.collectAck(), { type: "ack", bytes: 10 });
  assert.equal(w.collectAck(), null);
  const l = new AckCreditTracker(); l.receive(0); l.receive(-3); l.receive(1.5); l.writeCompleted("nope" as never);
  assert.equal(l.collectAck(), null);
  l.reset(); assert.deepEqual(l.totals, { received: 0, acked: 0, framesSent: 0 });
});

test("classification + bounded backoff tables", () => {
  assert.deepEqual(classifyCloseCode(1000), { reason: "terminal_exited", canRetry: true, autoReconnect: false });
  assert.deepEqual(classifyCloseCode(1008), { reason: "policy_closed", canRetry: true, autoReconnect: false });
  for (const c of [1002, 1007, 1009]) assert.equal(classifyCloseCode(c).reason, "protocol_error");
  assert.equal(classifyCloseCode(1012).reason, "drain");
  assert.equal(classifyCloseCode(1013).reason, "service_restart");
  assert.equal(classifyCloseCode(1014).reason, "bad_gateway");
  assert.equal(classifyCloseCode(1011).reason, "internal_error");
  for (const c of [1001, 1006, 9999, undefined, null]) assert.equal(classifyCloseCode(c).autoReconnect, true);
  const u = classifyTicketStatus(401); assert.equal(u.reason, "ticket_unauthorized"); assert.equal(u.canRetry, false); assert.equal(u.unauthorized, true);
  assert.equal(classifyTicketStatus(403).reason, "ticket_forbidden");
  assert.equal(classifyTicketStatus(404).canRetry, true);
  for (const s of [429, 500, 502, 503, 504]) assert.equal(classifyTicketStatus(s).autoReconnect, true);
  assert.equal(classifyTicketStatus(400).canRetry, false);
  assert.equal(classifyTicketError(new AttachTicketHttpError(403, "n")).reason, "ticket_forbidden");
  assert.equal(classifyTicketError(new TypeError("x")).reason, "network_error");
  const z = () => 0;
  assert.deepEqual([1, 2, 3, 4, 5, 6, 7, 0].map((a) => reconnectDelayMs(a, z)), [250, 500, 1000, 2000, 4000, 8000, 8000, 250]);
  assert.equal(reconnectDelayMs(1, () => 0.5), 375);
  assert.equal(reconnectDelayMs(1, () => 1), 500);
});

test("effectiveAttachState scope/visibility gate", () => {
  const live: AttachConnectionState = { kind: "live", reason: "ready", canRetry: false, attempt: 0, maxAttempts: ATTACH_MAX_ATTEMPTS, cols: 160, rows: 32 };
  const base = { scopeAddress: "a", selectedAddress: "a", observeVisible: true, state: live };
  assert.equal(effectiveAttachState(base), live);
  for (const patch of [{ scopeAddress: "b" }, { selectedAddress: "b" }, { selectedAddress: null }, { observeVisible: false }])
    assert.equal(effectiveAttachState({ ...base, ...patch }), IDLE_ATTACH_STATE);
  const fb: AttachConnectionState = { kind: "fallback", reason: "ticket_forbidden", canRetry: false, attempt: 1, maxAttempts: 6 };
  assert.equal(effectiveAttachState({ ...base, state: fb }), fb);
});

test("OrderedTerminalWriter FIFO ordering and throw/dispose safety", async () => {
  const order: string[] = [];
  const w = new OrderedTerminalWriter();
  const bytes = (s: string) => new TextEncoder().encode(s);
  w.enqueueData(bytes("A"), (_d, cb) => { order.push("write-A"); queueMicrotask(cb); }, () => order.push("done-A"));
  w.enqueueSize(132, 36, () => order.push("resize"));
  w.enqueueData(bytes("B"), (_d, cb) => { order.push("write-B"); cb(); }, () => order.push("done-B"));
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(order, ["write-A", "done-A", "resize", "write-B", "done-B"]);
  const w2 = new OrderedTerminalWriter();
  w2.enqueueData(bytes("x"), () => { throw new Error("boom"); });
  await new Promise((r) => setTimeout(r, 5));
  w2.dispose();
  assert.equal(w2.pending, 0);
});

test("diagnose/sanitize/terminalMachine classify bridge errors", () => {
  assert.equal(terminalMachine("n199/tmux-p0"), "n199");
  assert.equal(terminalMachine("host:1234"), "host");
  assert.equal(terminalMachine("plain"), null);
  assert.equal(terminalMachine("  "), null);
  const diag = diagnoseAttachFailure(
    { kind: "error", reason: "ticket_unauthorized", detail: "HTTP 401", retryable: false, attempt: 1, nextRetryMs: null },
    "n199/tmux-p0",
    "en",
  );
  assert.match(diag.headline, /401/);
  assert.match(diag.rawDetail ?? "", /401/);
  assert.equal(sanitizeAttachDetail("ticket_unauthorized"), "HTTP 401");
  assert.equal(sanitizeAttachDetail("drain", "close code 1012 because restart"), "close 1012");
  assert.equal(sanitizeAttachDetail("ticket_forbidden", "attach-ticket HTTP 403 denied"), "HTTP 403");
});

test("interactive frame bounds constants", () => {
  assert.equal(ATTACH_MAX_ATTEMPTS, 6);
  assert.ok(buildResizeFrame(2, 2).cols >= 2);
  assert.throws(() => buildResizeFrame(1, 200), /col|min|max/i);
});

// ---- controller lifecycle --------------------------------------------------
test("controller happy path mints, opens, ready, forwards input in interactive mode", async () => {
  const h = harness({ mintTicket: async () => ({ ticket: "ticket-1", subprotocol: ATTACH_WS_PROTOCOL, protocol: "spawn-attach-ticket", mode: "interactive", expires_in_secs: 30 }) });
  const ws = await startOpen(h);
  ws.text(JSON.stringify({ type: "ready", mode: "interactive", address: "t1", cols: 120, rows: 40 }));
  await flush();
  ws.text(JSON.stringify({ type: "size", cols: 100, rows: 30 }));
  await flush();
  h.ctl.sendInput("ls\n");
  await flush();
  assert.ok(ws.sent.some((f) => JSON.parse(f).type === "input"));
  assert.ok(h.states.some((s) => s.kind === "live"));
  h.ctl.stop();
  assert.ok(ws.closed.some((c) => c.code === 1000));
});

test("observe controller never sends input even when live", async () => {
  const h = harness();
  const ws = await startOpen(h);
  ws.text(ready()); await flush();
  h.ctl.sendInput("ls\n"); await flush();
  assert.equal(ws.sent.some((f) => JSON.parse(f).type === "input"), false);
});

test("401 ticket -> unauthorized fallback, no retry, global gate", async () => {
  const h = harness({ mintTicket: async () => { throw new AttachTicketHttpError(401, "unauthorized"); } });
  h.ctl.start("t1"); await flush();
  assert.equal(h.unauth, 1);
  const last = h.states.at(-1)!;
  assert.equal(last.kind, "fallback");
  if (last.kind === "fallback") assert.equal(last.reason, "ticket_unauthorized");
  assert.equal(FakeWS.instances.length, 0);
});

test("404 ticket -> not_found fallback offers manual retry", async () => {
  const h = harness({ mintTicket: async () => { throw new AttachTicketHttpError(404, "nope"); } });
  h.ctl.start("t1"); await flush();
  const last = h.states.at(-1)!;
  assert.equal(last.kind, "fallback");
  if (last.kind === "fallback") { assert.equal(last.reason, "ticket_not_found"); assert.equal(last.canRetry, true); }
});

test("1012 close schedules reconnect with fresh ticket", async () => {
  const h = harness();
  const ws = await startOpen(h);
  ws.closeWith(1012, "drain");
  await flush();
  assert.equal(h.timers.pending.size, 1);
  await h.timers.fireOnly();
  await flush();
  assert.ok(FakeWS.instances.length >= 2, "reconnect opened a second socket");
  assert.ok(h.tickets.length >= 2, "fresh ticket minted");
});

test("protocol mismatch closes 1000 and falls back protocol_error without retry", async () => {
  const h = harness();
  h.ctl.start("t1"); await flush();
  const ws = FakeWS.instances.at(-1)!;
  ws.open("wrong.protocol");
  await flush();
  assert.ok(ws.closed.some((c) => c.code === 1000));
  const last = h.states.at(-1)!;
  assert.equal(last.kind, "fallback");
  if (last.kind === "fallback") assert.equal(last.reason, "protocol_error");
});

test("stop cancels and hides visibility reconnect", async () => {
  const h = harness();
  h.ctl.start("t1"); await flush();
  h.ctl.stop();
  assert.equal(h.vis, null);
  h.hidden.v = true;
  h.vis?.();
  await flush();
  assert.equal(FakeWS.instances.length, 1);
});

test("isHoverOnlyMouseReport drops bare ?1003h hover motion and preserves clicks, drags, wheel, and text", () => {
  for (const hover of ["\x1b[<35;12;34M", "\x1b[<39;1;1M", "\x1b[<43;80;24m", "\x1b[<35;1;1M\x1b[<35;2;1M", "\x1b[M\x43\x21\x21"]) {
    assert.equal(isHoverOnlyMouseReport(hover), true, `expected hover filtered: ${JSON.stringify(hover)}`);
  }
  for (const keep of [
    "\x1b[<0;10;20M", "\x1b[<0;10;20m", "\x1b[<32;10;20M", "\x1b[<64;10;20M", "\x1b[<65;10;20M",
    "\x1b[M\x20\x21\x21", "\x1b[M\x60\x21\x21", "hello", "\x1b[200~\x1b[<35;1;1M\x1b[201~", "\x1b[<35;1;1Ma",
  ]) {
    assert.equal(isHoverOnlyMouseReport(keep), false, `expected input preserved: ${JSON.stringify(keep)}`);
  }
});

test("TerminalInputWriter buffers while unavailable, flushes on live, caps bytes and keeps Ctrl-C/paste close", () => {
  const transport = { open: false };
  const sent: string[] = [];
  const pending: Array<() => void> = [];
  const writer = new TerminalInputWriter(
    (chunk) => {
      if (!transport.open) return false;
      sent.push(chunk);
      return true;
    },
    (run) => pending.push(run),
  );
  const run = () => {
    while (pending.length) pending.shift()!();
  };
  writer.sendInput("abc");
  writer.sendInput("def");
  run();
  assert.deepEqual(sent, []);
  transport.open = true;
  writer.flush();
  run();
  assert.equal(sent.join(""), "abcdef");

  transport.open = false;
  sent.length = 0;
  writer.sendInput("x".repeat(70 * 1024));
  run();
  assert.equal(sent.length, 0);
  transport.open = true;
  writer.flush();
  run();
  assert.equal(sent.join("").length, TERMINAL_INPUT_BUFFER_MAX_BYTES);

  sent.length = 0;
  writer.sendInput("\x1b[200~hello");
  run();
  assert.deepEqual(sent, ["\x1b[200~hello"]);
  transport.open = false;
  sent.length = 0;
  writer.sendInput("partial");
  writer.sendInput("\x03");
  run();
  assert.deepEqual(sent, []);
  transport.open = true;
  writer.flush();
  run();
  assert.deepEqual(sent, ["\x1b[201~", "\x03"]);
});
