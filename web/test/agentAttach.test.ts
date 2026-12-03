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
  ATTACH_MAX_ATTEMPTS,
  ATTACH_WS_PROTOCOL,
  buildAckFrame,
  classifyCloseCode,
  classifyTicketError,
  classifyTicketStatus,
  attachSubprotocols,
  attachStreamPath,
  attachTicketPath,
  attachWebSocketUrl,
  parseAttachTextMessage,
  parseReadyMessage,
  parseSizeMessage,
  reconnectDelayMs,
  type AgentAttachPorts,
  type AttachConnectionState,
  type AttachReadyMessage,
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

  close(code?: number, reason?: string): void {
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
    onBinary: (bytes) => binaries.push(bytes),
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
  for (const bad of [
    null,
    undefined,
    "ready",
    { type: "ready" },
    { type: "ready", mode: "interactive", address: "t1", cols: 80, rows: 24 },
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

test("protocol mismatch on open -> 1008 fallback protocol_error, no auto retry", async () => {
  const h = makeHarness();
  const ws = await startAndOpen(h, "t1", "spawn-attach-ticket-ticket-1"); // server must echo only v1

  assert.equal(lastState(h).kind, "fallback");
  assert.equal(lastState(h).reason, "protocol_error");
  assert.equal(lastState(h).canRetry, true);
  assert.equal(h.timers.pending.size, 0, "protocol errors are manual-only");
  assert.deepEqual(ws.closed.at(-1), { code: 1008, reason: "spawn-terminal.v1 required" });
  assert.equal(h.tickets.length, 1);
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

  // Resolve the STALE first ticket late: its continuation must be discarded.
  resolvers[0]({ ticket: "stale-ticket", subprotocol: ATTACH_WS_PROTOCOL, mode: "observe" });
  await flushMicrotasks();
  assert.equal(FakeWebSocket.instances.length, 0, "stale ticket resolution creates no socket");

  // Resolve the current ticket: the live epoch proceeds.
  resolvers[1]({ ticket: "current-ticket", subprotocol: ATTACH_WS_PROTOCOL, mode: "observe" });
  await flushMicrotasks();
  assert.equal(FakeWebSocket.instances.length, 1);
  const ws = FakeWebSocket.instances[0];
  assert.equal(ws.url, "ws://console.test/api/agents/t2/attach");
  assert.deepEqual([...ws.protocols], [ATTACH_WS_PROTOCOL, "spawn-attach-ticket-current-ticket"]);
});
