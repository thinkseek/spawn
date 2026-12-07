// Unit tests for the Track 2B observe attach core (Issue #452 PR 2B,
// Umbrella #263): URL/protocol helpers, strict parsers, the ack credit
// tracker, classification tables, deterministic backoff, and the injectable
// controller's epoch cancellation / reconnect / fallback behavior.
//
// Run: `node --test web/test/agentAttach.test.ts` (Node 22 type stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import {
  AckCreditTracker,
  AgentAttachController,
  AttachTicketHttpError,
  ATTACH_CONNECT_TIMEOUT_MS,
  ATTACH_MAX_ATTEMPTS,
  ATTACH_WS_PROTOCOL,
  ATTACH_INPUT_MAX_UTF8_BYTES,
  OrderedTerminalWriter,
  buildAckFrame,
  buildInputFrame,
  buildResizeFrame,
  clampAttachGrid,
  classifyCloseCode,
  classifyTicketError,
  classifyTicketStatus,
  effectiveAttachState,
  IDLE_ATTACH_STATE,
  attachSubprotocols,
  attachStreamPath,
  attachTicketPath,
  attachWebSocketUrl,
  diagnoseAttachFailure,
  parseAttachTicketResponse,
  parseAttachTextMessage,
  parseReadyMessage,
  parseSizeMessage,
  reconnectDelayMs,
  sanitizeAttachDetail,
  terminalMachine,
  utf8ByteLength,
  type AgentAttachPorts,
  type AttachBinaryContext,
  type AttachConnectionState,
  type AttachReadyMessage,
  type AttachScopeInput,
  type AttachSizeMessage,
  type AttachTicketResponse,
  type AttachWebSocketLike,
} from "../src/agentAttach.ts";

// ---------------------------------------------------------------------------
// Deterministic fakes
// ---------------------------------------------------------------------------

async function flushMicrotasks(count = 12): Promise<void> {
  for (let i = 0; i < count; i += 1) {
    await Promise.resolve();
  }
}

class FakeTimers {
  private nextId = 1;
  readonly pending = new Map<number, () => void>();

  setTimer = (fn: () => void, _ms: number): number => {
    const id = this.nextId += 1;
    this.pending.set(id, fn);
    return id;
  };

  clearTimer = (id: number): void => {
    this.pending.delete(id);
  };

  /** Fire the single pending timer (the controller keeps at most one) and
   * drain the microtasks its async connect() schedules. */
  async fireOnly(): Promise<void> {
    const entries = [...this.pending.entries()];
    assert.equal(entries.length, 1, `expected exactly one pending timer, got ${entries.length}`);
    const [id, fn] = entries[0];
    this.pending.delete(id);
    fn();
    await flushMicrotasks();
  }
}

class FakeWebSocket implements AttachWebSocketLike {
  static instances: FakeWebSocket[] = [];

  readonly url: string;
  readonly protocols: readonly string[];
  protocol = "";
  readyState = 0; // CONNECTING
  binaryType?: string;
  readonly sent: string[] = [];
  readonly closed: Array<{ code?: number; reason?: string }> = [];
  onopen: ((event?: unknown) => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  onclose: ((event: { code: number; reason?: string }) => void) | null = null;
  onerror: ((event?: unknown) => void) | null = null;

  constructor(url: string, protocols: readonly string[]) {
    this.url = url;
    this.protocols = protocols;
    FakeWebSocket.instances.push(this);
  }

  send(data: string): void {
    if (this.readyState !== 1) throw new Error("send on non-open fake socket");
    this.sent.push(data);
  }

  /** WHATWG CloseEvent code grammar: omitted, 1000, or 3000–4999.
   * The real WebSocket constructor/close() throws InvalidAccessError
   * (DOMException) for anything else; the controller's protocol-mismatch
   * path must therefore use 1000 rather than a policy code on the client. */
  close(code?: number, reason?: string): void {
    if (code !== undefined) {
      const valid = code === 1000 || (Number.isInteger(code) && code >= 3000 && code <= 4999);
      if (!valid) {
        throw new DOMException(`Invalid close code: ${String(code)}`, "InvalidAccessError");
      }
    }
    this.closed.push({ code, reason });
    this.readyState = 3;
  }

  // -- test drivers --
  open(protocol: string = ATTACH_WS_PROTOCOL): void {
    this.protocol = protocol;
    this.readyState = 1;
    this.onopen?.();
  }

  receiveText(text: string): void {
    this.onmessage?.({ data: text });
  }

  receiveBinary(bytes: ArrayBuffer | Uint8Array): void {
    this.onmessage?.({ data: bytes });
  }

  closeWith(code: number, reason = ""): void {
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
}

interface Harness {
  controller: AgentAttachController;
  timers: FakeTimers;
  states: AttachConnectionState[];
  readyMessages: AttachReadyMessage[];
  sizeMessages: AttachSizeMessage[];
  binaries: ArrayBuffer[];
  binaryCtxs: AttachBinaryContext[];
  unauthorizedCalls: number;
  exitedCalls: number;
  tickets: Array<{ address: string; signal: AbortSignal; ticket: string }>;
  visibilityHandler: (() => void) | null;
  hidden: { value: boolean };
  ports: AgentAttachPorts;
}

function makeHarness(overrides: Partial<AgentAttachPorts> = {}): Harness {
  FakeWebSocket.instances = [];
  const timers = new FakeTimers();
  const states: AttachConnectionState[] = [];
  const readyMessages: AttachReadyMessage[] = [];
  const sizeMessages: AttachSizeMessage[] = [];
  const binaries: ArrayBuffer[] = [];
  const binaryCtxs: AttachBinaryContext[] = [];
  const tickets: Harness["tickets"] = [];
  const hidden = { value: false };
  let unauthorizedCalls = 0;
  let exitedCalls = 0;
  let visibilityHandler: (() => void) | null = null;

  const defaultMint = async (address: string, signal: AbortSignal): Promise<AttachTicketResponse> => {
    const n = tickets.length + 1;
    const ticket = `ticket-${n}`;
    tickets.push({ address, signal, ticket });
    return {
      ticket,
      subprotocol: ATTACH_WS_PROTOCOL,
      protocol: "spawn-attach-ticket",
      mode: "observe",
      expires_in_secs: 30,
    };
  };

  const ports: AgentAttachPorts = {
    location: { protocol: "http:", host: "console.test" },
    mintTicket: defaultMint,
    createWebSocket: (url, protocols) => new FakeWebSocket(url, protocols),
    setTimer: timers.setTimer,
    clearTimer: timers.clearTimer,
    random: () => 0,
    isDocumentHidden: () => hidden.value,
    onVisibilityChange: (handler) => {
      visibilityHandler = handler;
      return () => {
        visibilityHandler = null;
      };
    },
    onState: (state) => states.push(state),
    onReady: (message) => readyMessages.push(message),
    onSize: (message) => sizeMessages.push(message),
    onBinary: (bytes, ctx) => {
      binaries.push(bytes);
      binaryCtxs.push(ctx);
    },
    onUnauthorized: () => {
      unauthorizedCalls += 1;
    },
    onTerminalExited: () => {
      exitedCalls += 1;
    },
    ...overrides,
  };

  const controller = new AgentAttachController(ports);
  return {
    controller,
    timers,
    states,
    readyMessages,
    sizeMessages,
    binaries,
    binaryCtxs,
    get unauthorizedCalls() {
      return unauthorizedCalls;
    },
    get exitedCalls() {
      return exitedCalls;
    },
    tickets,
    get visibilityHandler() {
      return visibilityHandler;
    },
    hidden,
    ports,
  } as Harness;
}

function lastState(h: Harness): AttachConnectionState {
  const state = h.states[h.states.length - 1];
  assert.ok(state, "expected at least one state emission");
  return state;
}

async function startAndOpen(h: Harness, address = "t1", protocol = ATTACH_WS_PROTOCOL): Promise<FakeWebSocket> {
  h.controller.start(address);
  await flushMicrotasks();
  const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.ok(ws, "expected a WebSocket to be created");
  ws.open(protocol);
  return ws;
}

function readyFrame(address = "t1", cols = 80, rows = 24): string {
  return JSON.stringify({ type: "ready", mode: "observe", address, cols, rows });
}

// ---------------------------------------------------------------------------
// Helpers / URLs / protocols
// ---------------------------------------------------------------------------

test("attach URL and protocol helpers match the backend route grammar", () => {
  assert.equal(attachTicketPath("t1"), "/api/agents/t1/attach-ticket");
  assert.equal(attachStreamPath("t1"), "/api/agents/t1/attach");
  assert.equal(
    attachWebSocketUrl({ protocol: "http:", host: "console.test:8080" }, "t1"),
    "ws://console.test:8080/api/agents/t1/attach",
  );
  assert.equal(
    attachWebSocketUrl({ protocol: "https:", host: "edge.example" }, "agent-7"),
    "wss://edge.example/api/agents/agent-7/attach",
  );
  assert.deepEqual(attachSubprotocols("abc123"), [
    ATTACH_WS_PROTOCOL,
    "spawn-attach-ticket-abc123",
  ]);
  assert.throws(() => attachTicketPath("../etc"), /invalid terminal address/);
  assert.throws(() => attachStreamPath(""), /invalid terminal address/);
  assert.throws(() => attachSubprotocols(""), /non-empty/);
});

// ---------------------------------------------------------------------------
// Parsers
// ---------------------------------------------------------------------------

test("ready/size parsers accept only strict positive-integer frames", () => {
  assert.deepEqual(parseReadyMessage({ type: "ready", mode: "observe", address: "t1", cols: 120, rows: 40 }), {
    type: "ready",
    mode: "observe",
    address: "t1",
    cols: 120,
    rows: 40,
  });
  // Native interactive sessions carry mode:"interactive" on the ready frame.
  assert.deepEqual(parseReadyMessage({ type: "ready", mode: "interactive", address: "n199/tmux-p0", cols: 132, rows: 43 }), {
    type: "ready",
    mode: "interactive",
    address: "n199/tmux-p0",
    cols: 132,
    rows: 43,
  });
  for (const bad of [
    null,
    undefined,
    "ready",
    { type: "ready" },
    { type: "ready", mode: "snapshot", address: "t1", cols: 80, rows: 24 },
    { type: "ready", mode: undefined, address: "t1", cols: 80, rows: 24 },
    { type: "ready", mode: "observe", address: "", cols: 80, rows: 24 },
    { type: "ready", mode: "observe", address: "t1", cols: 0, rows: 24 },
    { type: "ready", mode: "observe", address: "t1", cols: -1, rows: 24 },
    { type: "ready", mode: "observe", address: "t1", cols: 80.5, rows: 24 },
    { type: "ready", mode: "observe", address: "t1", cols: "80", rows: 24 },
  ]) {
    assert.equal(parseReadyMessage(bad), null, `ready should reject ${JSON.stringify(bad)}`);
  }

  assert.deepEqual(parseSizeMessage({ type: "size", cols: 100, rows: 30 }), {
    type: "size",
    cols: 100,
    rows: 30,
  });
  for (const bad of [
    { type: "size", cols: 0, rows: 30 },
    { type: "size", cols: 100, rows: 0 },
    { type: "resize", cols: 100, rows: 30 },
    { type: "size", cols: 100.2, rows: 30 },
  ]) {
    assert.equal(parseSizeMessage(bad), null, `size should reject ${JSON.stringify(bad)}`);
  }

  assert.deepEqual(parseAttachTextMessage(readyFrame("t1", 90, 25)), {
    type: "ready",
    mode: "observe",
    address: "t1",
    cols: 90,
    rows: 25,
  });
  assert.deepEqual(parseAttachTextMessage(JSON.stringify({ type: "size", cols: 1, rows: 2 })), {
    type: "size",
    cols: 1,
    rows: 2,
  });
  assert.equal(parseAttachTextMessage("not json{"), null);
  assert.equal(parseAttachTextMessage(JSON.stringify({ type: "ping" })), null);
});

test("buildAckFrame emits the exact server-accepted shape", () => {
  assert.deepEqual(buildAckFrame(64), { type: "ack", bytes: 64 });
  for (const bad of [0, -1, 1.5, Number.NaN, "64"]) {
    assert.throws(() => buildAckFrame(bad as number), /positive integer/);
  }
});

// ---------------------------------------------------------------------------
// Ack credit tracker
// ---------------------------------------------------------------------------

test("AckCreditTracker coalesces completed chunks and never over-acks", () => {
  const tracker = new AckCreditTracker();
  assert.equal(tracker.collectAck(), null, "no completed bytes -> no ack");

  tracker.receive(64);
  tracker.writeCompleted(64);
  assert.deepEqual(tracker.collectAck(), { type: "ack", bytes: 64 });
  assert.deepEqual(tracker.totals, { received: 64, acked: 64, framesSent: 1 });
  assert.equal(tracker.outstandingCredit, 0);
  assert.equal(tracker.coalescedBytes, 0);
  assert.equal(tracker.collectAck(), null);

  // Coalescing across two frames into one ack.
  tracker.receive(100);
  tracker.receive(50);
  tracker.writeCompleted(100);
  tracker.writeCompleted(50);
  assert.deepEqual(tracker.collectAck(), { type: "ack", bytes: 150 });
  assert.deepEqual(tracker.totals, { received: 214, acked: 214, framesSent: 2 });

  // Callback ordering: partial completion flushes partial acks.
  tracker.receive(100);
  tracker.writeCompleted(40);
  assert.deepEqual(tracker.collectAck(), { type: "ack", bytes: 40 });
  tracker.writeCompleted(60);
  assert.deepEqual(tracker.collectAck(), { type: "ack", bytes: 60 });

  // Defensive clamp: more write-completed bytes than credit can ever ack
  // only the credit; the remainder waits for future received bytes.
  const weird = new AckCreditTracker();
  weird.receive(10);
  weird.writeCompleted(100);
  assert.deepEqual(weird.collectAck(), { type: "ack", bytes: 10 });
  assert.equal(weird.collectAck(), null);
  weird.receive(5);
  assert.deepEqual(weird.collectAck(), { type: "ack", bytes: 5 });

  // Invalid inputs are ignored.
  const loose = new AckCreditTracker();
  loose.receive(0);
  loose.receive(-3);
  loose.receive(1.5);
  loose.writeCompleted("nope" as unknown as number);
  assert.equal(loose.collectAck(), null);

  loose.reset();
  assert.deepEqual(loose.totals, { received: 0, acked: 0, framesSent: 0 });
});

// ---------------------------------------------------------------------------
// Classification + backoff
// ---------------------------------------------------------------------------

test("close-code classification table matches the coordinator contract", () => {
  assert.deepEqual(classifyCloseCode(1000), {
    reason: "terminal_exited",
    canRetry: true,
    autoReconnect: false,
  });
  assert.deepEqual(classifyCloseCode(1008), {
    reason: "policy_closed",
    canRetry: true,
    autoReconnect: false,
  });
  for (const code of [1002, 1007, 1009]) {
    assert.equal(classifyCloseCode(code).reason, "protocol_error", code);
    assert.equal(classifyCloseCode(code).autoReconnect, false, code);
    assert.equal(classifyCloseCode(code).canRetry, true, code);
  }
  for (const code of [1001, 1011, 1012, 1013, 1014, 1006, 1005, 1015, 9999, undefined, null]) {
    const c = classifyCloseCode(code);
    assert.equal(c.autoReconnect, true, `code ${String(code)} should auto-reconnect`);
    assert.equal(c.canRetry, true, `code ${String(code)} should be manually retryable`);
  }
  assert.equal(classifyCloseCode(1012).reason, "drain");
  assert.equal(classifyCloseCode(1013).reason, "service_restart");
  assert.equal(classifyCloseCode(1014).reason, "bad_gateway");
  assert.equal(classifyCloseCode(1011).reason, "internal_error");
  assert.equal(classifyCloseCode(1001).reason, "going_away");
  assert.equal(classifyCloseCode(1006).reason, "abnormal_closure");
});

test("ticket HTTP status classification drives retry/auth behavior", () => {
  const unauth = classifyTicketStatus(401);
  assert.equal(unauth.reason, "ticket_unauthorized");
  assert.equal(unauth.canRetry, false);
  assert.equal(unauth.autoReconnect, false);
  assert.equal(unauth.unauthorized, true);

  const forbidden = classifyTicketStatus(403);
  assert.equal(forbidden.reason, "ticket_forbidden");
  assert.equal(forbidden.canRetry, false);
  assert.equal(forbidden.unauthorized, undefined);

  const notFound = classifyTicketStatus(404);
  assert.equal(notFound.reason, "ticket_not_found");
  assert.equal(notFound.canRetry, true);
  assert.equal(notFound.autoReconnect, false);

  for (const status of [429, 500, 502, 503, 504]) {
    const c = classifyTicketStatus(status);
    assert.equal(c.autoReconnect, true, `status ${status}`);
    assert.equal(c.canRetry, true, `status ${status}`);
  }
  assert.equal(classifyTicketStatus(400).canRetry, false);
  assert.equal(classifyTicketError(new AttachTicketHttpError(403, "nope")).reason, "ticket_forbidden");
  assert.equal(classifyTicketError(new TypeError("Failed to fetch")).reason, "network_error");
});

test("reconnectDelayMs is bounded exponential with injectable jitter", () => {
  const zero = () => 0;
  assert.equal(reconnectDelayMs(1, zero), 250);
  assert.equal(reconnectDelayMs(2, zero), 500);
  assert.equal(reconnectDelayMs(3, zero), 1_000);
  assert.equal(reconnectDelayMs(4, zero), 2_000);
  assert.equal(reconnectDelayMs(5, zero), 4_000);
  assert.equal(reconnectDelayMs(6, zero), 8_000);
  assert.equal(reconnectDelayMs(7, zero), 8_000, "cap at 8s");
  assert.equal(reconnectDelayMs(0, zero), 250, "non-positive attempt clamps to 1");
  assert.equal(reconnectDelayMs(1, () => 0.5), 250 + 125);
  assert.equal(reconnectDelayMs(1, () => 1), 250 + 250);
});

// ---------------------------------------------------------------------------
// Controller: happy path + ack framing
// ---------------------------------------------------------------------------

test("controller mints ticket, opens subprotocols, reaches live and sends acks", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1");

  assert.equal(h.tickets.length, 1);
  assert.equal(h.tickets[0].address, "t1");
  assert.ok(h.tickets[0].signal instanceof AbortSignal);
  assert.equal(ws.url, "ws://console.test/api/agents/t1/attach");
  assert.deepEqual([...ws.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-ticket-1"]);
  assert.equal(ws.binaryType, "arraybuffer");

  ws.receiveText(readyFrame("t1", 80, 24));
  assert.equal(lastState(h).kind, "live");
  assert.equal(lastState(h).cols, 80);
  assert.equal(lastState(h).rows, 24);
  assert.deepEqual(h.readyMessages, [{ type: "ready", mode: "observe", address: "t1", cols: 80, rows: 24 }]);

  // Size frame updates grid without a new ready.
  ws.receiveText(JSON.stringify({ type: "size", cols: 120, rows: 40 }));
  assert.deepEqual(h.sizeMessages, [{ type: "size", cols: 120, rows: 40 }]);
  assert.equal(lastState(h).cols, 120);
  assert.equal(lastState(h).rows, 40);

  // Binary is normalized and forwarded.
  const payload = new Uint8Array([0xe4, 0xb8, 0xad]); // 中 in UTF-8
  ws.receiveBinary(payload);
  assert.equal(h.binaries.length, 1);
  assert.equal(h.binaries[0].byteLength, 3);
  assert.deepEqual(new Uint8Array(h.binaries[0]), payload);

  // Ack only goes out while open and only with positive integers.
  assert.equal(h.controller.sendAck(64), true);
  assert.deepEqual(ws.sent, [JSON.stringify({ type: "ack", bytes: 64 })]);
  assert.equal(h.controller.sendAck(0), false);
  assert.equal(h.controller.sendAck(-1), false);
});

test("controller ignores malformed ready frames and unknown text", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h);
  const statesBefore = h.states.length;

  ws.receiveText(JSON.stringify({ type: "ready", mode: "observe", address: "t1", cols: 0, rows: 24 }));
  ws.receiveText("not json");
  ws.receiveText(JSON.stringify({ type: "nope" }));

  assert.equal(h.states.length, statesBefore, "malformed frames must not emit state");
  assert.equal(h.readyMessages.length, 0);
  assert.equal(lastState(h).kind, "connecting");
});

test("protocol mismatch on open -> close 1000 unexpected subprotocol + fallback protocol_error, no auto retry", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1", "spawn-attach-ticket-ticket-1"); // server must echo only v1

  assert.equal(lastState(h).kind, "fallback");
  assert.equal(lastState(h).reason, "protocol_error");
  assert.equal(lastState(h).canRetry, true);
  assert.match(lastState(h).detail ?? "", /negotiated protocol "spawn-attach-ticket-ticket-1"/);
  assert.equal(h.timers.pending.size, 0, "protocol errors are manual-only");
  // WHATWG grammar: the client-side close must use 1000 (1008 would make a
  // real browser throw InvalidAccessError and never close the socket).
  assert.deepEqual(ws.closed.at(-1), { code: 1000, reason: "unexpected subprotocol" });
  assert.equal(ws.readyState, 3);
  assert.equal(h.tickets.length, 1);

  // A later close event from the already-detached socket must not schedule a
  // reconnect or emit another state.
  const statesBefore = h.states.length;
  ws.closeWith(1008, "policy");
  await flushMicrotasks();
  assert.equal(h.states.length, statesBefore);
  assert.equal(h.timers.pending.size, 0);
});

test("FakeWebSocket.close enforces the WHATWG close-code grammar", () => {
  const ws = new FakeWebSocket("ws://x", [ATTACH_WS_PROTOCOL]);
  assert.doesNotThrow(() => ws.close());
  assert.deepEqual(ws.closed.at(-1), { code: undefined, reason: undefined });

  const ok = new FakeWebSocket("ws://x", []);
  assert.doesNotThrow(() => ok.close(1000, "normal"));
  assert.doesNotThrow(() => ok.close(3000));
  assert.doesNotThrow(() => ok.close(4999, "app"));
  assert.deepEqual(ok.closed.map((c) => c.code), [1000, 3000, 4999]);

  for (const badCode of [1001, 1007, 1008, 1009, 1011, 1012, 2999, 5000, -1, 1.5]) {
    const bad = new FakeWebSocket("ws://x", []);
    assert.throws(
      () => bad.close(badCode),
      (error: unknown) =>
        error instanceof DOMException &&
        error.name === "InvalidAccessError" &&
        /Invalid close code/.test(error.message),
      `code ${String(badCode)} must be rejected`,
    );
    assert.equal(bad.closed.length, 0, "rejected close must not record");
    assert.equal(bad.readyState, 0, "rejected close must not flip readyState");
  }
});

// ---------------------------------------------------------------------------
// Epoch / stale switch / stop
// ---------------------------------------------------------------------------

test("address switch bumps epoch: old socket closed 1000 and late events ignored", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.receiveText(readyFrame("t1", 80, 24));
  assert.equal(lastState(h).kind, "live");

  h.controller.start("t2");
  await flushMicrotasks();

  // Old socket is detached + normal-closed; a fresh ticket/socket for t2.
  assert.deepEqual(ws1.closed.at(-1), { code: 1000, reason: "viewport switch" });
  assert.equal(h.tickets.length, 2);
  assert.equal(h.tickets[1].address, "t2");
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1);
  assert.equal(ws2.url, "ws://console.test/api/agents/t2/attach");
  assert.deepEqual([...ws2.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-ticket-2"]);

  // Late events from the stale epoch must not move the state machine. The
  // new epoch's own connecting emission is already counted below.
  const statesBeforeStaleEvents = h.states.length;
  ws1.receiveText(readyFrame("t1", 1, 1));
  ws1.receiveBinary(new ArrayBuffer(8));
  ws1.closeWith(1012, "late drain");
  assert.equal(h.states.length, statesBeforeStaleEvents, "stale epoch events ignored");
  assert.equal(h.binaries.length, 0, "stale binary not forwarded");

  // New epoch reaches live for t2.
  ws2.open();
  ws2.receiveText(readyFrame("t2", 100, 30));
  assert.equal(lastState(h).kind, "live");
  assert.equal(lastState(h).cols, 100);
  assert.deepEqual(h.readyMessages.map((m) => m.address), ["t1", "t2"]);
});

test("stop() closes the socket 1000, emits canceled, and rejects later retry", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1");

  h.controller.stop();
  assert.deepEqual(ws.closed.at(-1), { code: 1000, reason: "viewport unmount" });
  assert.equal(lastState(h).kind, "idle");
  assert.equal(lastState(h).reason, "canceled");

  const ticketsBefore = h.tickets.length;
  h.controller.retry();
  await flushMicrotasks();
  assert.equal(h.tickets.length, ticketsBefore, "destroyed controller does not reconnect");
});

test("invalid address emits a non-retryable fallback without touching ports", () => {
  const h = makeHarness();
  h.controller.start("../bad");
  assert.equal(lastState(h).kind, "fallback");
  assert.equal(lastState(h).reason, "ticket_bad_request");
  assert.equal(lastState(h).canRetry, false);
  assert.equal(h.tickets.length, 0);
  assert.equal(FakeWebSocket.instances.length, 0);
});

// ---------------------------------------------------------------------------
// Reconnect: 1012 auto-reconnect with fresh ticket + attempt reset on ready
// ---------------------------------------------------------------------------

test("1012 close schedules bounded reconnect with a fresh ticket and resets budget on ready", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.receiveText(readyFrame("t1", 80, 24));
  assert.equal(lastState(h).kind, "live");

  ws1.closeWith(1012, "service draining");
  const reconnectState = lastState(h);
  assert.equal(reconnectState.kind, "reconnecting");
  assert.equal(reconnectState.reason, "drain");
  assert.equal(reconnectState.canRetry, true);
  assert.equal(reconnectState.delayMs, 250, "first failure uses base backoff with jitter=0");
  assert.equal(reconnectState.attempt, 1);
  assert.equal(h.timers.pending.size, 1);

  await h.timers.fireOnly();
  assert.equal(h.tickets.length, 2, "reconnect mints a FRESH ticket");
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1);
  assert.deepEqual([...ws2.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-ticket-2"]);
  assert.equal(ws1.closed.length, 0, "server-initiated close is not echoed by the controller");

  ws2.open();
  ws2.receiveText(readyFrame("t1", 100, 30));
  assert.equal(lastState(h).kind, "live");
  assert.equal(lastState(h).cols, 100);
  assert.equal(h.readyMessages.length, 2);

  // A later drop after ready gets a fresh budget: the scheduled attempt is 1
  // again rather than 2.
  ws2.closeWith(1012);
  assert.equal(lastState(h).kind, "reconnecting");
  assert.equal(lastState(h).attempt, 1, "attempt budget reset by ready");
  assert.equal(lastState(h).delayMs, 250);
});

test("manual retry from a manual-only fallback mints a fresh session", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.closeWith(1008, "only ack accepted");
  assert.equal(lastState(h).reason, "policy_closed");
  assert.equal(h.timers.pending.size, 0);
  assert.equal(h.tickets.length, 1);

  h.controller.retry();
  await flushMicrotasks();
  assert.equal(h.tickets.length, 2);
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1);
  ws2.open();
  ws2.receiveText(readyFrame("t1"));
  assert.equal(lastState(h).kind, "live");
});

// ---------------------------------------------------------------------------
// Fallback classifications through the controller
// ---------------------------------------------------------------------------

test("1008 policy close reaches fallback policy_closed with retry offered", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1");
  ws.closeWith(1008, "binary frames are not accepted on an observe session");
  const state = lastState(h);
  assert.equal(state.kind, "fallback");
  assert.equal(state.reason, "policy_closed");
  assert.equal(state.canRetry, true);
  assert.match(state.detail ?? "", /1008/);
  assert.equal(h.timers.pending.size, 0);
});

test("1000 terminal exit reaches fallback and signals snapshot refresh", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1");
  ws.receiveText(readyFrame("t1"));
  ws.closeWith(1000, "terminal connection closed");
  const state = lastState(h);
  assert.equal(state.kind, "fallback");
  assert.equal(state.reason, "terminal_exited");
  assert.equal(state.canRetry, true);
  assert.equal(h.exitedCalls, 1, "onTerminalExited fires for the console snapshot refresh");
  assert.equal(h.timers.pending.size, 0, "terminal exit is not auto-reconnected");
});

test("401 ticket rejection -> unauthorized fallback, global auth gate, no retry", async () => {
  const h = makeHarness({
    mintTicket: async () => {
      throw new AttachTicketHttpError(401, "ticket invalid or already used");
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();
  const state = lastState(h);
  assert.equal(state.kind, "fallback");
  assert.equal(state.reason, "ticket_unauthorized");
  assert.equal(state.canRetry, false);
  assert.equal(h.unauthorizedCalls, 1);
  assert.equal(h.timers.pending.size, 0);
  assert.equal(FakeWebSocket.instances.length, 0);
});

test("403 ticket rejection -> forbidden fallback, no auth gate, no retry", async () => {
  const h = makeHarness({
    mintTicket: async () => {
      throw new AttachTicketHttpError(403, "origin mismatch");
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();
  const state = lastState(h);
  assert.equal(state.kind, "fallback");
  assert.equal(state.reason, "ticket_forbidden");
  assert.equal(state.canRetry, false);
  assert.equal(h.unauthorizedCalls, 0);
});

test("404 ticket rejection -> not_found fallback with manual retry", async () => {
  const h = makeHarness({
    mintTicket: async () => {
      throw new AttachTicketHttpError(404, "agent not found");
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();
  assert.equal(lastState(h).reason, "ticket_not_found");
  assert.equal(lastState(h).canRetry, true);
  assert.equal(h.timers.pending.size, 0);
});

test("network rejection of the ticket is auto-retried with backoff", async () => {
  let calls = 0;
  const h = makeHarness({
    mintTicket: async () => {
      calls += 1;
      throw new TypeError("Failed to fetch");
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();
  assert.equal(lastState(h).kind, "reconnecting");
  assert.equal(lastState(h).reason, "network_error");
  assert.equal(lastState(h).delayMs, 250);
  assert.equal(calls, 1);

  await h.timers.fireOnly();
  assert.equal(calls, 2);
  assert.equal(lastState(h).kind, "reconnecting");
});

test("six consecutive transient failures exhaust the budget into retryable fallback", async () => {
  const h = makeHarness({
    mintTicket: async () => {
      throw new AttachTicketHttpError(503, "busy");
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();

  for (let attempt = 1; attempt < ATTACH_MAX_ATTEMPTS; attempt += 1) {
    assert.equal(lastState(h).kind, "reconnecting", `attempt ${attempt} failure schedules retry`);
    await h.timers.fireOnly();
  }
  // The sixth failure is classified as exhaustion.
  const final = lastState(h);
  assert.equal(final.kind, "fallback");
  assert.equal(final.reason, "retries_exhausted");
  assert.equal(final.canRetry, true);
  assert.equal(h.timers.pending.size, 0);

  // Manual retry opens a fresh budget and succeeds once the ticket port
  // recovers (the controller holds the same ports object).
  h.ports.mintTicket = async (_address: string, _signal: AbortSignal) => ({
    ticket: "recovery-ticket",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe" as const,
    expires_in_secs: 30,
  });
  h.controller.retry();
  await flushMicrotasks();
  const ws = FakeWebSocket.instances.at(-1);
  assert.ok(ws);
  assert.deepEqual([...ws.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-recovery-ticket"]);
  ws.open();
  ws.receiveText(readyFrame("t1"));
  assert.equal(lastState(h).kind, "live");
});

// ---------------------------------------------------------------------------
// Visibility pause / resume
// ---------------------------------------------------------------------------

test("reconnect while hidden pauses; visibility resume connects immediately", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.receiveText(readyFrame("t1"));

  h.hidden.value = true;
  ws1.closeWith(1012);
  const paused = lastState(h);
  assert.equal(paused.kind, "reconnecting");
  assert.equal(paused.pausedHidden, true);
  assert.equal(h.timers.pending.size, 0, "hidden reconnect does not arm a timer");
  assert.equal(h.tickets.length, 1);
  assert.ok(typeof h.visibilityHandler === "function");

  h.hidden.value = false;
  h.visibilityHandler?.();
  await flushMicrotasks();
  assert.equal(h.tickets.length, 2, "visibility resume mints immediately");
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2);
  ws2.open();
  ws2.receiveText(readyFrame("t1"));
  assert.equal(lastState(h).kind, "live");
});

test("backoff timer firing while hidden re-pauses instead of connecting", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.closeWith(1012);
  assert.equal(h.timers.pending.size, 1);

  h.hidden.value = true;
  // Fire the timer callback directly (FakeTimers.fireOnly drains microtasks).
  await h.timers.fireOnly();
  assert.equal(h.tickets.length, 1, "timer callback while hidden must not connect");
  assert.equal(lastState(h).pausedHidden, true);

  h.hidden.value = false;
  h.visibilityHandler?.();
  await flushMicrotasks();
  assert.equal(h.tickets.length, 2);
});

// ---------------------------------------------------------------------------
// Abort / stale ticket
// ---------------------------------------------------------------------------

test("start switch discards a late resolution of the stale ticket fetch", async () => {
  // A ticket port that ignores the AbortSignal and resolves whenever the
  // test chooses: the epoch guard (not abort alone) must drop stale results.
  const resolvers: Array<(value: AttachTicketResponse) => void> = [];
  const h = makeHarness({
    mintTicket: () =>
      new Promise<AttachTicketResponse>((resolve) => {
        resolvers.push(resolve);
      }),
  });

  h.controller.start("t1");
  await flushMicrotasks();
  assert.equal(resolvers.length, 1);

  // Switch address while the first ticket is still in flight.
  h.controller.start("t2");
  await flushMicrotasks();
  assert.equal(resolvers.length, 2);

  // Resolve the STALE first ticket late: its continuation must be discarded
  // by the epoch guard before the strict response parser runs.
  resolvers[0]({
    ticket: "stale-ticket",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe",
    expires_in_secs: 30,
  });
  await flushMicrotasks();
  assert.equal(FakeWebSocket.instances.length, 0, "stale ticket resolution creates no socket");

  // Resolve the current ticket with the exact strict body the Rust endpoint
  // emits: the shared parser must accept it and open the socket.
  resolvers[1]({
    ticket: "current-ticket",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe",
    expires_in_secs: 30,
  });
  await flushMicrotasks();
  assert.equal(FakeWebSocket.instances.length, 1);
  const ws = FakeWebSocket.instances[0];
  assert.equal(ws.url, "ws://console.test/api/agents/t2/attach");
  assert.deepEqual([...ws.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-current-ticket"]);
});

// ---------------------------------------------------------------------------
// P2-1: shared strict attach-ticket response contract
// ---------------------------------------------------------------------------

test("parseAttachTicketResponse accepts the exact Rust ticket body shape", () => {
  const good: AttachTicketResponse = {
    ticket: "0123456789abcdef0123456789abcdef",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe",
    expires_in_secs: 30,
  };
  assert.deepEqual(parseAttachTicketResponse(good), good);
  // R3 P2-3: the TTL is an integer second count; positive integers pass,
  // fractional TTLs fail closed (see the dedicated R3 contract test).
  assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: 1 })?.expires_in_secs, 1);
  assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: 30 })?.expires_in_secs, 30);
  assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: 0.5 }), null);
  assert.equal(parseAttachTicketResponse({ ...good, expires_in_secs: 1.5 }), null);
});

test("R3 P2-3: ticket must be one RFC 7230 token and TTL a positive integer", () => {
  const good = {
    ticket: "fixture-ticket-452-0-0123456789abcdef",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe",
    expires_in_secs: 30,
  };
  // The two mandated teeth from the Author R3 brief: a slash-bearing ticket
  // (path/separator injection into the Sec-WebSocket-Protocol entry) and a
  // fractional TTL are both rejected.
  assert.equal(parseAttachTicketResponse({ ...good, ticket: "abc/def" }), null, "slash ticket rejected");
  assert.equal(
    parseAttachTicketResponse({ ...good, expires_in_secs: 1.5 }),
    null,
    "fractional TTL rejected",
  );

  // Every RFC 7230 token character class the regex allows is accepted,
  // including the punctuation that also appears in real fixture tokens.
  const allowedToken = "!#$%&'*+-.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
  assert.equal(
    parseAttachTicketResponse({ ...good, ticket: allowedToken })?.ticket,
    allowedToken,
    "full RFC 7230 token class accepted",
  );
  // The Rust minter emits 43-char unpadded URL-safe base64; that exact shape
  // must remain a strict subset of the grammar.
  const rustShape = "A".repeat(43);
  assert.equal(
    parseAttachTicketResponse({ ...good, ticket: rustShape })?.ticket,
    rustShape,
    "Rust 43-char URL-safe base64 ticket accepted",
  );
  const rustUrlSafe = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
  assert.equal(rustUrlSafe.length, 64);
  assert.equal(
    parseAttachTicketResponse({ ...good, ticket: rustUrlSafe })?.ticket,
    rustUrlSafe,
    "URL-safe base64 alphabet accepted",
  );

  // Separator / delimiter characters that would break the single
  // Sec-WebSocket-Protocol token entry are rejected, one by one.
  const separatorTickets = [
    "a/b",
    "a=b",
    "a:b",
    "a;b",
    "a,b",
    "a?b",
    "a@b",
    "a(b)",
    "a[b]",
    "a{b}",
    'a"b',
    "a\\b",
    "a b",
    "a\tb",
    "a\nb",
    "a\x00b",
    "a\x7fb",
    "aé b",
  ];
  for (const ticket of separatorTickets) {
    assert.equal(
      parseAttachTicketResponse({ ...good, ticket }),
      null,
      `separator/non-token ticket must be rejected: ${JSON.stringify(ticket)}`,
    );
  }

  // Integer TTL discipline: zero/negative/non-integer/non-number all fail.
  for (const ttl of [0, -1, 0.1, 0.999, 1.0001, 1.5, 2.25, Number.NaN, Number.POSITIVE_INFINITY, "30", null, undefined]) {
    assert.equal(
      parseAttachTicketResponse({ ...good, expires_in_secs: ttl as number }),
      null,
      `non-positive-integer TTL must be rejected: ${JSON.stringify(ttl)}`,
    );
  }
  // Boundary positive integers pass.
  for (const ttl of [1, 2, 30, 3600]) {
    assert.equal(
      parseAttachTicketResponse({ ...good, expires_in_secs: ttl })?.expires_in_secs,
      ttl,
      `positive integer TTL accepted: ${ttl}`,
    );
  }
});

test("parseAttachTicketResponse fails closed on every contract drift", () => {
  const good = {
    ticket: "ticket-abc_123",
    subprotocol: ATTACH_WS_PROTOCOL,
    protocol: "spawn-attach-ticket",
    mode: "observe",
    expires_in_secs: 30,
  };
  const bad: unknown[] = [
    null,
    undefined,
    "spawn-attach-ticket",
    42,
    [],
    {},
    { ...good, ticket: "" },
    { ...good, ticket: "has space" },
    { ...good, ticket: "has\ttab" },
    { ...good, ticket: "has\nnewline" },
    { ...good, ticket: "a,b" },
    { ...good, ticket: "a,b c" },
    // R3 P2-3: full RFC 7230 token grammar — slash and other separators.
    { ...good, ticket: "a/b" },
    { ...good, ticket: "a=b" },
    { ...good, ticket: "a:b" },
    { ...good, ticket: "a;b" },
    { ...good, ticket: "a?b" },
    { ...good, ticket: "a@b" },
    { ...good, ticket: "a(b)" },
    { ...good, ticket: "a[b]" },
    { ...good, ticket: "a{b}" },
    { ...good, ticket: 'a"b' },
    { ...good, ticket: "a\\b" },
    { ...good, subprotocol: "spawn-terminal.v2" },
    { ...good, subprotocol: "" },
    { ...good, subprotocol: "spawn-attach-ticket" },
    { ...good, protocol: "spawn-attach" },
    { ...good, protocol: "spawn-terminal.v1" },
    { ...good, protocol: undefined },
    // Both modes are valid ticket envelopes; unknown mode strings fail closed.
    { ...good, mode: "snapshot" },
    { ...good, mode: "readonly" },
    { ...good, mode: undefined },
    { ...good, expires_in_secs: 0 },
    { ...good, expires_in_secs: -30 },
    // R3 P2-3: TTL must be an integer second count.
    { ...good, expires_in_secs: 0.5 },
    { ...good, expires_in_secs: 1.5 },
    { ...good, expires_in_secs: 2.25 },
    { ...good, expires_in_secs: Number.NaN },
    { ...good, expires_in_secs: Number.POSITIVE_INFINITY },
    { ...good, expires_in_secs: "30" },
    { ...good, expires_in_secs: undefined },
    // Extra fields are tolerated (forward-compatible), but the required
    // discriminators above are not.
  ];
  for (const candidate of bad) {
    assert.equal(
      parseAttachTicketResponse(candidate),
      null,
      `ticket body must be rejected: ${JSON.stringify(candidate)}`,
    );
  }
  assert.ok(parseAttachTicketResponse({ ...good, extraFutureField: 1 }), "unknown fields tolerated");
  const interactiveTicket = parseAttachTicketResponse({ ...good, mode: "interactive" });
  assert.ok(interactiveTicket, "interactive ticket envelope parses");
  assert.equal(interactiveTicket?.mode, "interactive");
});

test("controller rejects a minted ticket that fails the shared strict parser and backs off", async () => {
  let mints = 0;
  const h = makeHarness({
    mintTicket: async () => {
      mints += 1;
      return {
        ticket: "loose ticket", // whitespace-bearing token
        subprotocol: ATTACH_WS_PROTOCOL,
        protocol: "spawn-attach-ticket",
        mode: "observe",
        expires_in_secs: 30,
      } as AttachTicketResponse;
    },
  });
  h.controller.start("t1");
  await flushMicrotasks();
  const state = lastState(h);
  assert.equal(state.kind, "reconnecting");
  assert.equal(state.reason, "protocol_error");
  assert.match(state.detail ?? "", /strict validation/);
  assert.equal(state.delayMs, 250, "first backoff with injected zero jitter");
  assert.equal(FakeWebSocket.instances.length, 0, "no socket is opened from an invalid ticket");
  assert.equal(h.timers.pending.size, 1, "parse failure schedules the bounded reconnect");
  assert.equal(mints, 1);

  // Firing the backoff re-mints; the strict parser runs again and the same
  // drift keeps the session on the reconnect path (budget exhaustion is
  // covered by the 503 table test).
  await h.timers.fireOnly();
  assert.equal(mints, 2);
  assert.equal(FakeWebSocket.instances.length, 0);
  assert.equal(lastState(h).reason, "protocol_error");
});

// ---------------------------------------------------------------------------
// P1-3: scoped effective attach state
// ---------------------------------------------------------------------------

test("effectiveAttachState gates the live state on scope and visibility", () => {
  const live: AttachConnectionState = {
    kind: "live",
    reason: "ready",
    canRetry: false,
    attempt: 0,
    maxAttempts: ATTACH_MAX_ATTEMPTS,
    cols: 160,
    rows: 32,
  };
  const base: AttachScopeInput = {
    scopeAddress: "observe-452",
    selectedAddress: "observe-452",
    observeVisible: true,
    state: live,
  };
  // Every gate open -> the controller state passes through by reference.
  assert.equal(effectiveAttachState(base), live);

  // P1-3 core: the viewport is scoped to {address, generation}; while the
  // selection is a different agent (e.g. 403 agent A -> live B switch), the
  // scoped controller state must not drive the strip/poll cadence.
  const closedPatches: Array<Partial<AttachScopeInput>> = [
    { scopeAddress: "observe-ext-403", selectedAddress: "observe-452" },
    { scopeAddress: "observe-452", selectedAddress: "observe-ext-403" },
    { selectedAddress: null },
    { observeVisible: false },
  ];
  for (const patch of closedPatches) {
    const out = effectiveAttachState({ ...base, ...patch });
    assert.equal(out, IDLE_ATTACH_STATE, `gate closed by ${JSON.stringify(patch)} yields idle sentinel`);
    assert.equal(out.kind, "idle");
    assert.equal(out.reason, "idle");
    assert.equal(out.canRetry, false);
  }

  // A real fallback state passes through while the layer is live-visible so
  // the compact notice strip can offer Retry.
  const fallback: AttachConnectionState = {
    kind: "fallback",
    reason: "ticket_forbidden",
    canRetry: false,
    attempt: 1,
    maxAttempts: ATTACH_MAX_ATTEMPTS,
    detail: "403",
  };
  assert.equal(effectiveAttachState({ ...base, state: fallback }), fallback);
});

// ---------------------------------------------------------------------------
// P1-6: OrderedTerminalWriter FIFO ordering
// ---------------------------------------------------------------------------

test("OrderedTerminalWriter orders write(A) -> resize(132x36) -> write(B) with a late A callback", async () => {
  const order: string[] = [];
  const doneCounts = { A: 0, B: 0 };
  let releaseA: (() => void) | null = null;
  const writer = new OrderedTerminalWriter();
  const chunkA = new Uint8Array([0x41]);
  const chunkB = new Uint8Array([0x42]);

  writer.enqueueData(
    chunkA,
    (data, cb) => {
      order.push(`write:${String.fromCharCode(data[0])}`);
      // xterm defers the parser callback; the resize and B must wait.
      releaseA = cb;
    },
    () => {
      doneCounts.A += 1;
      order.push("done:A");
    },
  );
  writer.enqueueSize(132, 36, (cols, rows) => {
    order.push(`resize:${cols}x${rows}`);
  });
  writer.enqueueData(
    chunkB,
    (data, cb) => {
      order.push(`write:${String.fromCharCode(data[0])}`);
      cb(); // B's parser completes immediately
    },
    () => {
      doneCounts.B += 1;
      order.push("done:B");
    },
  );

  await flushMicrotasks(4);
  assert.deepEqual(order, ["write:A"], "resize/B stay queued behind the pending A write");
  assert.equal(writer.pending, 3, "all three tasks are still unsettled");
  assert.equal(typeof releaseA, "function");

  // A's late callback fires (e.g. after a slow xterm parse across a frame).
  releaseA?.();
  await flushMicrotasks(10);

  assert.deepEqual(
    order.filter((entry) => entry.startsWith("write:") || entry.startsWith("resize:")),
    ["write:A", "resize:132x36", "write:B"],
    "wire/adapter call order is strictly FIFO",
  );
  assert.deepEqual(order, ["write:A", "done:A", "resize:132x36", "write:B", "done:B"]);
  assert.deepEqual(doneCounts, { A: 1, B: 1 }, "each completion callback runs exactly once");
  assert.equal(writer.pending, 0);
});

test("OrderedTerminalWriter survives a synchronous write throw and drops on dispose", async () => {
  const order: string[] = [];
  const writer = new OrderedTerminalWriter();

  writer.enqueueData(
    new Uint8Array([1]),
    () => {
      throw new Error("xterm disposed mid-write");
    },
    () => order.push("done-throw"),
  );
  writer.enqueueSize(10, 20, () => order.push("resize-after-throw"));
  await flushMicrotasks(6);
  assert.deepEqual(order, ["done-throw", "resize-after-throw"], "a throwing write does not poison the chain");

  // Disposal drops queued work; later enqueues are no-ops.
  const writer2 = new OrderedTerminalWriter();
  let released = false;
  writer2.enqueueData(
    new Uint8Array([2]),
    (_data, cb) => {
      // Never invoke cb; the task stays pending until dispose.
      void cb;
    },
    () => {
      released = true;
    },
  );
  await flushMicrotasks(2);
  writer2.dispose();
  writer2.enqueueSize(1, 1, () => order.push("resize-after-dispose"));
  await flushMicrotasks(6);
  assert.equal(released, false, "disposed writer never runs the completion");
  assert.deepEqual(order, ["done-throw", "resize-after-throw"], "post-dispose tasks are dropped");
});

// ---------------------------------------------------------------------------
// P1-5: monotonic conn ids + socket-bound ack contexts + stale callback no-op
// ---------------------------------------------------------------------------

test("binary contexts carry monotonic connIds and ack only on their exact socket", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  ws1.receiveText(readyFrame("t1", 160, 32));

  ws1.receiveBinary(Uint8Array.of(0x41, 0x42, 0x43, 0x44));
  await flushMicrotasks();
  assert.equal(h.binaryCtxs.length, 1);
  const ctx1 = h.binaryCtxs[0];
  assert.equal(ctx1.connId, 1, "first socket gets connId 1");
  assert.equal(ctx1.isActive(), true);
  assert.equal(ctx1.ack(4), true);
  assert.deepEqual(ws1.sent, [JSON.stringify({ type: "ack", bytes: 4 })]);

  // 1012 drain -> deterministic backoff (random injected 0 -> 250ms) ->
  // a fresh ticket and socket2.
  ws1.closeWith(1012, "drain");
  assert.equal(h.timers.pending.size, 1);
  await h.timers.fireOnly();
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1, "reconnect creates a new socket instance");
  ws2.open();
  ws2.receiveText(readyFrame("t1", 160, 32));

  assert.equal(ctx1.isActive(), false, "socket1 context is stale after reconnect");
  assert.equal(ctx1.ack(4), false, "stale context ack is dropped, never written to ws2");
  assert.deepEqual(ws2.sent, [], "socket2 has no frames from the stale context");
  assert.deepEqual(ws1.sent, [JSON.stringify({ type: "ack", bytes: 4 })], "ws1 keeps only its own ack");

  // A binary frame on socket2 gets connId 2 and a live context bound to ws2.
  ws2.receiveBinary(Uint8Array.of(0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42));
  await flushMicrotasks();
  assert.equal(h.binaryCtxs.length, 2);
  const ctx2 = h.binaryCtxs[1];
  assert.equal(ctx2.connId, 2, "connId is monotonic per controller");
  assert.equal(ctx2.isActive(), true);
  assert.equal(ctx2.ack(8), true);
  assert.deepEqual(ws2.sent, [JSON.stringify({ type: "ack", bytes: 8 })]);

  // The stale ctx still cannot write onto the current socket.
  assert.equal(ctx1.ack(4), false);
  assert.deepEqual(ws2.sent, [JSON.stringify({ type: "ack", bytes: 8 })]);
  assert.deepEqual(h.binaryCtxs.map((ctx) => ctx.connId), [1, 2]);
});

test("P1-5 composition: late socket1 write callback after 1012 reconnect produces zero frames on socket2", async () => {
  // Mirrors AgentObserveViewport's per-session wiring with the REAL
  // OrderedTerminalWriter + AckCreditTracker and the controller's REAL
  // socket-bound contexts: socket1's PTY chunk A is written to a fake xterm
  // whose completion callback is held until AFTER the 1012 reconnect and
  // socket2 is open. When A's callback finally fires, the session guard +
  // ctx.isActive() drop the ack; socket2 must receive no frame from A.
  let releaseA: (() => void) | null = null;
  const adapterOrder: string[] = [];
  const ctxs: AttachBinaryContext[] = [];
  const tracker1 = new AckCreditTracker();
  const writer1 = new OrderedTerminalWriter();
  const tracker2 = new AckCreditTracker();
  const writer2 = new OrderedTerminalWriter();

  const h = makeHarness({
    onBinary: (bytes, ctx) => {
      ctxs.push(ctx);
      const chunk = new Uint8Array(bytes);
      if (ctx.connId === 1) {
        tracker1.receive(chunk.byteLength);
        writer1.enqueueData(
          chunk,
          (data, cb) => {
            adapterOrder.push(`write:conn${ctx.connId}:${data.byteLength}B`);
            releaseA = cb; // slow xterm parse for socket1's chunk A
          },
          () => {
            // Exact AgentObserveViewport completion closure: debit tracker,
            // collect coalesced ack, and only ack while THIS ctx is active.
            tracker1.writeCompleted(chunk.byteLength);
            const frame = tracker1.collectAck();
            if (frame && ctx.isActive()) ctx.ack(frame.bytes);
          },
        );
      } else {
        tracker2.receive(chunk.byteLength);
        writer2.enqueueData(
          chunk,
          (data, cb) => {
            adapterOrder.push(`write:conn${ctx.connId}:${data.byteLength}B`);
            cb(); // socket2's chunk completes immediately
          },
          () => {
            tracker2.writeCompleted(chunk.byteLength);
            const frame = tracker2.collectAck();
            if (frame && ctx.isActive()) ctx.ack(frame.bytes);
          },
        );
      }
    },
  });

  const ws1 = await startAndOpen(h, "observe-452");
  ws1.receiveText(readyFrame("observe-452", 160, 32));

  // socket1 binary A (4 bytes); its xterm write callback is deferred.
  ws1.receiveBinary(Uint8Array.of(0x41, 0x41, 0x41, 0x41));
  await flushMicrotasks(4);
  assert.deepEqual(adapterOrder, ["write:conn1:4B"]);
  assert.equal(ws1.sent.length, 0, "A is not acked until its write completes");
  const ctx1 = ctxs[0];
  assert.ok(ctx1);

  // 1012 drain -> deterministic reconnect -> socket2 open + ready.
  ws1.closeWith(1012, "drain");
  await h.timers.fireOnly();
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1);
  ws2.open();
  ws2.receiveText(readyFrame("observe-452", 160, 32));
  assert.equal(ctx1.isActive(), false);

  // socket2 gets its own binary B (8 bytes) and completes/acks immediately.
  ws2.receiveBinary(Uint8Array.of(0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42, 0x42));
  await flushMicrotasks(6);
  assert.equal(ctxs.length, 2);
  assert.equal(ctxs[1].connId, 2);
  assert.equal(ctxs[1].isActive(), true);
  assert.deepEqual(ws2.sent, [JSON.stringify({ type: "ack", bytes: 8 })]);
  const framesOnWs2BeforeStaleCallback = ws2.sent.length;

  // NOW socket1's slow write callback fires — after socket2 is live.
  assert.ok(typeof releaseA === "function");
  releaseA?.();
  await flushMicrotasks(8);

  // The stale A completion attempted ctx1.ack -> false (bound to ws1, which
  // is detached/closed); nothing is written to socket2.
  assert.equal(ctx1.ack(4), false);
  assert.equal(ws2.sent.length, framesOnWs2BeforeStaleCallback, "stale socket1 callback emits ZERO frames on socket2");
  assert.deepEqual(ws2.sent, [JSON.stringify({ type: "ack", bytes: 8 })]);
  assert.deepEqual(ws1.sent, [], "socket1 never sent an ack for A (its callback landed post-reconnect)");
  assert.deepEqual(adapterOrder, ["write:conn1:4B", "write:conn2:8B"]);

  // Cleanup: stop the controller and dispose writers.
  h.controller.stop();
  writer1.dispose();
  writer2.dispose();
});

test("terminalMachine and diagnoseAttachFailure classify remote bridge and auth errors cleanly", () => {
  assert.equal(terminalMachine("n252/w1"), "n252");
  assert.equal(terminalMachine("mac24:term"), "mac24");
  assert.equal(terminalMachine("local-worker"), null);
  assert.equal(terminalMachine("  "), null);

  const remote503 = diagnoseAttachFailure(
    {
      kind: "fallback",
      reason: "ticket_unavailable",
      canRetry: true,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
      detail: "attach-ticket 503: bridge disconnected at /run/secret.sock",
    },
    "n252/w1",
    "zh",
  );
  assert.match(remote503.headline, /503/);
  assert.match(remote503.hint, /n252/);
  assert.doesNotMatch(remote503.hint, /切到「?快照|switch to Snapshot/i);
  assert.equal(remote503.rawDetail, "HTTP 503");

  assert.equal(sanitizeAttachDetail("abnormal_closure", "close 1006: /var/secret"), "close 1006");
  assert.equal(sanitizeAttachDetail("network_error", "Failed to fetch https://secret"), "network");
  assert.equal(sanitizeAttachDetail("idle", "leaked string"), null);

  const unauthEn = diagnoseAttachFailure(
    {
      kind: "fallback",
      reason: "ticket_unauthorized",
      canRetry: false,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    },
    "mac24/term",
    "en",
  );
  assert.match(unauthEn.headline, /401/);
  assert.doesNotMatch(unauthEn.hint, /switch to Snapshot|use Snapshot mode/i);

  const protocolEn = diagnoseAttachFailure(
    {
      kind: "fallback",
      reason: "protocol_error",
      canRetry: true,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    },
    "local",
    "en",
  );
  assert.doesNotMatch(protocolEn.hint, /switch to Snapshot|use Snapshot mode/i);

  const notFoundZh = diagnoseAttachFailure(
    {
      kind: "fallback",
      reason: "ticket_not_found",
      canRetry: true,
      attempt: 1,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
    },
    "local",
    "zh",
  );
  assert.doesNotMatch(notFoundZh.hint, /切到「?快照/);
});

// ---------------------------------------------------------------------------
// Native interactive mode (ttyd-style bidirectional terminal):
// frame builders, grid URL hints, controller mode gating and the exact
// JSON control frames handed to the WebSocket.
// ---------------------------------------------------------------------------

test("interactive frame builders enforce the shared wire bounds", () => {
  assert.deepEqual(buildInputFrame("ls\n"), { type: "input", data: "ls\n" });
  assert.deepEqual(buildInputFrame("中文输入"), { type: "input", data: "中文输入" });
  assert.equal(utf8ByteLength("中文"), 6);
  assert.equal(utf8ByteLength("a".repeat(64 * 1024)), ATTACH_INPUT_MAX_UTF8_BYTES);
  // Exactly 64 KiB of UTF-8 is legal; one extra byte throws.
  assert.doesNotThrow(() => buildInputFrame("a".repeat(64 * 1024)));
  assert.throws(() => buildInputFrame(""), /non-empty/);
  assert.throws(() => buildInputFrame("中".repeat(30_000)), /65536/); // 90_000 UTF-8 bytes

  assert.deepEqual(buildResizeFrame(132, 43), { type: "resize", cols: 132, rows: 43 });
  for (const [cols, rows] of [
    [1, 24],
    [501, 24],
    [120, 1],
    [120, 201],
    [120.5, 24],
    [Number.NaN, 24],
  ]) {
    assert.throws(() => buildResizeFrame(cols, rows), /resize bounds/, `${cols}x${rows} must be rejected`);
  }
  assert.deepEqual(clampAttachGrid(0, 0), { cols: 2, rows: 2 });
  assert.deepEqual(clampAttachGrid(9999, 9999), { cols: 500, rows: 200 });
  assert.deepEqual(clampAttachGrid(100.4, 30.6), { cols: 100, rows: 31 });

  assert.equal(
    attachWebSocketUrl({ protocol: "http:", host: "console.test" }, "n199/tmux-p0", { cols: 132, rows: 43 }),
    "ws://console.test/api/agents/n199%2Ftmux-p0/attach?cols=132&rows=43",
  );
  // Missing/non-positive grid hints omit the query (observe back-compat).
  assert.equal(
    attachWebSocketUrl({ protocol: "https:", host: "edge.example" }, "t1", { cols: 0, rows: 24 }),
    "wss://edge.example/api/agents/t1/attach",
  );
});

test("interactive controller mints mode, opens the grid URL and forwards input/resize frames", async () => {
  const mintCalls: Array<{ address: string; mode: AttachMode }> = [];
  const h = makeHarness({
    mintTicket: async (address: string, _signal: AbortSignal, mode: AttachMode) => {
      mintCalls.push({ address, mode });
      return {
        ticket: "interactive-ticket-0001",
        subprotocol: ATTACH_WS_PROTOCOL,
        protocol: "spawn-attach-ticket",
        mode: "interactive",
        expires_in_secs: 30,
      };
    },
  });

  h.controller.start("n199/tmux-p0", { mode: "interactive", cols: 132, rows: 43 });
  await flushMicrotasks();
  assert.deepEqual(mintCalls, [{ address: "n199/tmux-p0", mode: "interactive" }]);

  const ws = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.ok(ws, "interactive session creates a socket");
  assert.equal(
    ws.url,
    "ws://console.test/api/agents/n199%2Ftmux-p0/attach?cols=132&rows=43",
    "initial full-grid hint rides the WS query",
  );
  assert.deepEqual([...ws.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-interactive-ticket-0001"]);
  // Before the socket opens / ready confirms, the optimistic mode is already
  // interactive but sendInput must still gate on readyState OPEN.
  assert.equal(h.controller.getMode(), "interactive");
  assert.equal(h.controller.sendInput("ls\n"), false, "send before open returns false");

  ws.open();
  ws.receiveText(JSON.stringify({ type: "ready", mode: "interactive", address: "n199/tmux-p0", cols: 132, rows: 43 }));
  const live = lastState(h);
  assert.equal(live.kind, "live");
  assert.equal(live.mode, "interactive");
  assert.equal(live.cols, 132);
  assert.equal(live.rows, 43);
  assert.equal(h.controller.getMode(), "interactive");
  assert.deepEqual(h.readyMessages, [{ type: "ready", mode: "interactive", address: "n199/tmux-p0", cols: 132, rows: 43 }]);

  // Physical keystrokes / quick-key bytes become exact JSON input frames.
  assert.equal(h.controller.sendInput("ls\n"), true);
  assert.equal(h.controller.sendInput("\x03"), true);
  assert.equal(h.controller.sendInput("中文"), true);
  assert.deepEqual(
    ws.sent.map((frame) => JSON.parse(frame)),
    [
      { type: "input", data: "ls\n" },
      { type: "input", data: "\x03" },
      { type: "input", data: "中文" },
    ],
  );

  // Resize frames use the bounded ADT shape and update the remembered grid.
  assert.equal(h.controller.sendResize(120, 40), true);
  assert.equal(h.controller.sendResize(500, 200), true);
  assert.equal(h.controller.sendResize(1, 24), false, "cols below 2 rejected client-side");
  assert.equal(h.controller.sendResize(120, 201), false, "rows above 200 rejected client-side");
  assert.deepEqual(
    ws.sent.slice(3).map((frame) => JSON.parse(frame)),
    [
      { type: "resize", cols: 120, rows: 40 },
      { type: "resize", cols: 500, rows: 200 },
    ],
  );
  // The ready state keeps the server-confirmed grid; the controller's
  // remembered hint (used by reconnect URLs) follows the successful resizes.
  assert.equal(h.controller.getState().cols, 132);

  // Oversized / empty payloads never reach the socket.
  const sentBefore = ws.sent.length;
  assert.equal(h.controller.sendInput(""), false);
  assert.equal(h.controller.sendInput("中".repeat(30_000)), false);
  assert.equal(ws.sent.length, sentBefore);

  // Retry re-mints the same requested mode and reuses the latest grid.
  h.controller.retry();
  await flushMicrotasks();
  assert.equal(mintCalls.length, 2);
  assert.deepEqual(mintCalls[1], { address: "n199/tmux-p0", mode: "interactive" });
  const ws2 = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.notEqual(ws2, ws);
  assert.match(ws2.url, /cols=500&rows=200/, "reconnect URL carries the latest resized grid");
});

test("observe controller never sends input/resize even when the socket is live", async () => {
  const h = makeHarness(); // default mint + ready are mode:"observe"
  const ws = await startAndOpen(h, "n199/tmux-p0");
  ws.receiveText(readyFrame("n199/tmux-p0", 80, 24));
  assert.equal(lastState(h).mode, "observe");
  assert.equal(h.controller.getMode(), "observe");

  assert.equal(h.controller.sendInput("ls\n"), false);
  assert.equal(h.controller.sendInput("\x03"), false);
  assert.equal(h.controller.sendResize(120, 40), false);
  assert.equal(ws.sent.length, 0, "an observe session emits no control frames from the controller");

  // A ready frame downgrading an optimistic interactive request also gates.
  const downgrade = makeHarness({
    mintTicket: async () => ({
      ticket: "downgrade-ticket-1",
      subprotocol: ATTACH_WS_PROTOCOL,
      protocol: "spawn-attach-ticket",
      mode: "observe",
      expires_in_secs: 30,
    }),
  });
  downgrade.controller.start("t1", { mode: "interactive", cols: 100, rows: 30 });
  await flushMicrotasks();
  const wsD = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.equal(downgrade.controller.getMode(), "observe", "minted ticket mode is authoritative");
  wsD.open();
  wsD.receiveText(readyFrame("t1", 100, 30));
  assert.equal(downgrade.controller.sendInput("x"), false);
  assert.equal(downgrade.controller.sendResize(100, 30), false);
  assert.equal(wsD.sent.length, 0);
});

test("start normalizes an unknown requested mode to observe and clamps the interactive grid hint", async () => {
  const mintCalls: AttachMode[] = [];
  const h = makeHarness({
    mintTicket: async (_address: string, _signal: AbortSignal, mode: AttachMode) => {
      mintCalls.push(mode);
      return {
        ticket: `mode-fallback-ticket-${mintCalls.length}`,
        subprotocol: ATTACH_WS_PROTOCOL,
        protocol: "spawn-attach-ticket",
        mode,
        expires_in_secs: 30,
      };
    },
  });

  // Unknown mode option -> observe mint and the historical bare URL (no grid
  // query for observe sessions).
  h.controller.start("t1", { mode: "bogus" as AttachMode, cols: 99999, rows: 1 });
  await flushMicrotasks();
  assert.deepEqual(mintCalls, ["observe"]);
  const observeWs = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.equal(observeWs.url, "ws://console.test/api/agents/t1/attach");

  // An explicit interactive start with out-of-range geometry clamps the hint
  // into the protocol bounds before building the WS URL.
  h.controller.start("t2", { mode: "interactive", cols: 99999, rows: 1 });
  await flushMicrotasks();
  assert.deepEqual(mintCalls, ["observe", "interactive"]);
  const interactiveWs = FakeWebSocket.instances[FakeWebSocket.instances.length - 1];
  assert.equal(
    interactiveWs.url,
    "ws://console.test/api/agents/t2/attach?cols=500&rows=2",
  );
});

test("hanging ticket mint triggers connect timeout, aborts signal, and schedules reconnect", async () => {
  assert.equal(ATTACH_CONNECT_TIMEOUT_MS, 12_000);
  const signals: AbortSignal[] = [];
  let mintCount = 0;
  const h = makeHarness({
    mintTicket: (_address, signal) => {
      mintCount += 1;
      signals.push(signal);
      if (mintCount === 1) {
        return new Promise<AttachTicketResponse>(() => {
          // Never settles: simulates a stalled network request.
        });
      }
      return Promise.resolve({
        ticket: "recovered-after-mint-timeout",
        subprotocol: ATTACH_WS_PROTOCOL,
        protocol: "spawn-attach-ticket",
        mode: "observe" as const,
        expires_in_secs: 30,
      });
    },
  });

  h.controller.start("t1");
  await flushMicrotasks();
  assert.equal(mintCount, 1);
  assert.equal(signals[0].aborted, false);
  assert.equal(lastState(h).kind, "connecting");
  assert.equal(h.timers.pending.size, 1);

  // Fire the connect timeout timer -> aborts signal and arms reconnect backoff.
  await h.timers.fireOnly();
  assert.equal(signals[0].aborted, true, "connect timeout aborts in-flight mintTicket");
  assert.equal(FakeWebSocket.instances.length, 0);
  const reconnecting = lastState(h);
  assert.equal(reconnecting.kind, "reconnecting");
  assert.equal(reconnecting.reason, "network_error");
  assert.equal(reconnecting.canRetry, true);
  assert.equal(h.timers.pending.size, 1);

  // Fire the backoff timer -> retries and reaches live on ready.
  await h.timers.fireOnly();
  assert.equal(mintCount, 2);
  const ws = FakeWebSocket.instances.at(-1);
  assert.ok(ws);
  ws.open();
  ws.receiveText(readyFrame("t1"));
  assert.equal(lastState(h).kind, "live");
  assert.equal(h.timers.pending.size, 0, "ready clears the connect timeout");
});

test("open WebSocket that never sends ready triggers connect timeout, closes 1000, and reconnects", async () => {
  const h = makeHarness();
  const ws1 = await startAndOpen(h, "t1");
  assert.equal(lastState(h).kind, "connecting");
  assert.equal(h.timers.pending.size, 1);

  // Fire connect timeout while waiting on ready -> closes hung socket 1000.
  await h.timers.fireOnly();
  assert.deepEqual(ws1.closed.at(-1), { code: 1000, reason: "connect timeout" });
  const reconnecting = lastState(h);
  assert.equal(reconnecting.kind, "reconnecting");
  assert.equal(reconnecting.reason, "network_error");
  assert.equal(h.timers.pending.size, 1);

  // Fire backoff timer -> fresh ticket + socket reaches live.
  await h.timers.fireOnly();
  assert.equal(h.tickets.length, 2);
  const ws2 = FakeWebSocket.instances.at(-1);
  assert.ok(ws2 && ws2 !== ws1);
  ws2.open();
  ws2.receiveText(readyFrame("t1"));
  assert.equal(lastState(h).kind, "live");
  assert.equal(h.timers.pending.size, 0);
});
