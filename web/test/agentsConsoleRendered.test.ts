// The Agents console as react-dom renders it under `node --test`, against a
// terminal host that holds an answer back for as long as a test says. Each
// test is one way an action went wrong, or could, in exactly that wait
// (PR #297, review R3). What a pure test of the action chain cannot see is
// here: the commit phase a ref or a cleanup runs in, and what a click does
// while an earlier request is still out.
//
// Nothing is added to web/package.json for it (the dependency set check-web
// guards): `react`, `react-dom` and `typescript` are in web/node_modules
// already, the DOM is the stand-in in harness/miniDom.ts, and
// harness/tsxLoader.ts lets node load the view's `.tsx` files.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import type { TuiAction, TuiChoice, TuiSnapshot } from "../src/agentRuntime.ts";
import type { AgentStatus } from "../src/agentStatus.ts";
import type { FleetRead } from "../src/agentRoster.ts";
import type { AuthSessionInfo } from "../src/api.ts";
import type { FleetAgent } from "../src/fleet.ts";

import {
  installMiniDom,
  miniFire as fire,
  miniSettle as settle,
  type MiniElement,
  type MiniEvent,
} from "./harness/miniDom.ts";
import "./harness/tsxLoader.ts";

// ---------------------------------------------------------------------------
// Loading the view: its `.tsx` files, and react's shipped build
// ---------------------------------------------------------------------------

// The build that ships. Set before react is first imported, below.
process.env.NODE_ENV = "production";

const window = installMiniDom();
const document = window.document;

// ---------------------------------------------------------------------------
// The terminal host: `fetch`, answered from here
// ---------------------------------------------------------------------------

const guardOfTurn = (turn: number) => `0x${turn.toString(16).padStart(16, "0")}`;

function snapshotOf(address: string, turn: number): TuiSnapshot {
  return {
    address,
    cols: 80,
    rows: 24,
    live_state: { state: "live", pid: 4242 },
    title: "shell",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: false,
      styled_lines: [`screen after ${turn} action(s)`],
    },
    plain_lines: [`screen after ${turn} action(s)`],
    agent: "claude",
    agent_status: "idle",
    rule: null,
    blocker_visible: false,
    choices: [],
    guard: guardOfTurn(turn),
  };
}

/** A blocked Claude-Code-style question menu whose trailing footer carries
 * the explicit `Select with numbers [1-N]…` grammar (R2 Case A). */
function footerMenuSnapshot(address: string, turn: number, count = 3): TuiSnapshot {
  const choices: TuiChoice[] = Array.from({ length: count }, (_, i) => ({
    index: i + 1,
    label: `Option ${i + 1}`,
    selected: i === 0,
    line_index: 1 + i,
  }));
  const lines = [
    "Which action do you want?",
    ...choices.map((choice) => `${choice.selected ? "❯" : " "} ${choice.index}. ${choice.label}`),
    "",
    `Select with numbers [1-${count}]. Then Enter to submit or Escape to cancel:`,
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "question",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** A clean contiguous arrow-navigated numbered menu 1..=3 in line order
 * with exactly one selected anchor and no digit footer (R3 Case B happy
 * path: the R2 fixture additionally carried a mixed glyph row, which the R3
 * strict contract now rejects — see `mixedGlyphMenuSnapshot`). */
function arrowMenuSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: 3, label: "Gamma", selected: false, line_index: 3 },
  ];
  const lines = ["Pick a backend:", "❯ 1. Alpha", "  2. Beta", "  3. Gamma"];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "menu",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** The R2 wire shape: a 1..=3 arrow menu PLUS one unnumbered glyph-only
 * row the Rust parser emits with `index: null`. Under the R3 strict Case B
 * contract the whole menu fails closed (every choice disabled with the
 * drawer-guidance tooltip). */
function mixedGlyphMenuSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 1, label: "Alpha", selected: true, line_index: 1 },
    { index: 2, label: "Beta", selected: false, line_index: 2 },
    { index: 3, label: "Gamma", selected: false, line_index: 3 },
    { index: null, label: "glyph-only row", selected: false, line_index: 4 },
  ];
  const lines = [
    "Pick a backend:",
    "❯ 1. Alpha",
    "  2. Beta",
    "  3. Gamma",
    "  ◆ glyph-only row",
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "menu",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

/** A live `[1-2]` footer with a stray transcript row `3. Run diagnostics`
 * above the question. R3 P1-1a: the footer is authoritative; the stray row
 * is rendered disabled and its click must never fall through to Case B. */
function strayFooterSnapshot(address: string, turn: number): TuiSnapshot {
  const choices: TuiChoice[] = [
    { index: 3, label: "Run diagnostics", selected: false, line_index: 0 },
    { index: 1, label: "Option 1", selected: true, line_index: 2 },
    { index: 2, label: "Option 2", selected: false, line_index: 3 },
  ];
  const lines = [
    "3. Run diagnostics",
    "Which action do you want?",
    "❯ 1. Option 1",
    "  2. Option 2",
    "",
    "Select with numbers [1-2]. Then Enter to submit or Escape to cancel:",
  ];
  return {
    address,
    cols: 100,
    rows: 30,
    live_state: { state: "live", pid: 4242 },
    title: "question",
    fidelity: {
      fidelity: "styled_vt",
      cursor: { row: 0, col: 0 },
      alt_screen: true,
      styled_lines: lines,
    },
    plain_lines: lines,
    agent: "claude",
    agent_status: "blocked",
    rule: "question_menu",
    blocker_visible: true,
    choices,
    guard: guardOfTurn(turn),
  };
}

function discoveredTerminal(address: string, workspace = "/repo") {
  return {
    address,
    machine: null,
    name: `worker-${address}`,
    origin: {
      kind: "spawn_managed",
      owner_session: "sess-1",
      terminal_name: `spawn-${address}`,
      workspace,
    },
    state: { state: "live", pid: 4242 },
    cwd: workspace,
    title: "shell",
    argv: ["claude"],
    labels: {},
    cols: 80,
    rows: 24,
    agent: "claude",
    agent_status: "idle",
    turn: 0,
    keep: false,
  };
}

/** One item of a terminal's persistent queue, as the server lists it. */
function queueItemOf(address: string, id: number, text: string) {
  return {
    id,
    terminal_address: address,
    agent_id: "claude",
    session_id: "sess-1",
    managed_session_id: null,
    idempotency_key: `key-${id}`,
    mode: "auto",
    text,
    position: id,
    status: "queued" as "queued" | "delivered",
    principal: "operator",
    revision: 1,
    error: null,
    created_at_ms: 1,
    updated_at_ms: 1,
    claimed_at_ms: null,
    lease_ms: 30_000,
    delivered_at_ms: null as number | null,
  };
}

type QueueDelivery = "dispatch" | "drain" | "promote";

function answer(status: number, body: unknown, read: () => void = () => undefined) {
  return {
    ok: status >= 200 && status < 300,
    status,
    headers: { get: () => null },
    async json() {
      read();
      return body;
    },
    async arrayBuffer() {
      return new ArrayBuffer(0);
    },
  };
}

function guardOfAction(action: TuiAction): string | undefined {
  if (action.action === "send_keys") return action.expected_guard;
  if (action.action === "send_text" && action.policy.kind === "only_if") {
    return action.policy.expected_guard;
  }
  return undefined;
}

/** Answers that wait until the test lets them go, each for one terminal. */
function gate() {
  let waiting: Array<{ address: string; resolve: () => void }> = [];
  return {
    get waiting(): number {
      return waiting.length;
    },
    /** Resolves on release; rejects as `fetch` does if the request is aborted,
     * and then waits no longer. */
    wait(address: string, signal: AbortSignal | null | undefined): Promise<void> {
      return new Promise<void>((resolve, reject) => {
        const held = { address, resolve };
        waiting.push(held);
        signal?.addEventListener("abort", () => {
          waiting = waiting.filter((other) => other !== held);
          reject(new DOMException("aborted", "AbortError"));
        });
      });
    },
    /** Let go of the answers for `address`, or of all of them. With `one`:
     * of exactly one, the request for `address` that arrived first or last. */
    release(address?: string, one?: "oldest" | "newest") {
      const matching = waiting.filter((held) => address === undefined || held.address === address);
      const released =
        one === undefined ? matching : matching.slice(...(one === "oldest" ? [0, 1] : [-1]));
      if (one !== undefined && released.length !== 1) {
        throw new Error(`release: no answer for ${address} is waiting`);
      }
      waiting = waiting.filter((held) => !released.includes(held));
      for (const held of released) held.resolve();
    },
  };
}

/** A terminal host with one guard per terminal. Every action a terminal takes
 * moves its guard; a guarded action carrying any other guard gets the
 * server's 409. A queue request that delivers (a dispatch, a drain, a
 * promote) is an action in both respects. A dispatch is kept under its
 * idempotency key, as spawn-cli's `dispatch_queue` keeps it: the same key
 * with the same terminal, mode and text is a replay that delivers nothing,
 * with any other it is a 409, and both are decided before the guard is
 * looked at. The test can hold screen reloads and action answers back. */
function terminalHost(addresses: readonly string[]) {
  const turns = new Map(addresses.map((address) => [address, 0]));
  const queues = new Map(addresses.map((address) => [address, [] as Array<ReturnType<typeof queueItemOf>>]));
  let queueIds = 0;
  const keys = new Map<
    string,
    { address: string; mode: string; text: string; item: ReturnType<typeof queueItemOf> }
  >();
  const snapshots = gate();
  const lists = gate();
  const answers = gate();
  const host = {
    /** Every action POST that reached the host, in arrival order. */
    actions: [] as Array<{ address: string; action: TuiAction; status: number }>,
    /** Every delivering queue POST that reached the host, in arrival order. */
    deliveries: [] as Array<{
      address: string;
      request: QueueDelivery;
      body: { expected_guard?: string; force?: boolean; text?: string; key?: string; mode?: string };
      status: number;
    }>,
    /** Put one item into a terminal's persistent queue, waiting to be delivered. */
    enqueue(address: string, text: string) {
      queues.get(address)?.push(queueItemOf(address, (queueIds += 1), text));
    },
    /** What happened, in order: the host's own entries and the test's marks. */
    timeline: [] as string[],
    /** When set, the snapshot route answers this factory instead of the
     * turn-based default; return null to fall back to `snapshotOf`. Lets R2
     * races present a footer menu at turn 0 and a cleared screen at turn >=1. */
    snapshotFor: null as null | ((address: string, turn: number) => TuiSnapshot | null),
    holdingSnapshots: false,
    /** While true, a held reload carries the screen as it was when the
     * request arrived: the host read it then, and the answer is late on its
     * way back. While false it is read on release. */
    answeringOnArrival: false,
    /** Screen reloads waiting for `releaseSnapshots`. */
    get heldSnapshots(): number {
      return snapshots.waiting;
    },
    /** While true, a read of a terminal's queue is answered on arrival and
     * its answer is held. */
    holdingQueueLists: false,
    get heldQueueLists(): number {
      return lists.waiting;
    },
    /** Let every held queue list go, and hold no more of them; with `one`,
     * only the one of `address` that arrived first, and the holding goes on. */
    releaseQueueLists(address?: string, one?: "oldest") {
      if (one === undefined) host.holdingQueueLists = false;
      lists.release(address, one);
    },
    /** While true, an action or a delivering queue request is taken at once
     * and its answer is held. */
    holdingActions: false,
    /** While true, every fetch rejects as offline. */
    networkOffline: false,
    /** While true, the next queue dispatch commits & executes on the server
     * then drops the TCP response (server-succeeded-but-response-lost). */
    dropResponseAfterCommit: false,
    nextQueueError: null as { status: number; body: unknown } | null,
    /** Exact execution count (turns applied) on `address`. */
    executions: (address: string) => turns.get(address) ?? 0,
    /** Snapshot of persisted queue items on `address`. */
    queueItems: (address: string) => (queues.get(address) ?? []).map((i) => ({ ...i })),
    /** While true, the next dispatch finds its key already kept for another
     * request, as after a request from elsewhere. The key stays kept. */
    keyTakenElsewhere: false,
    /** Terminals whose screen answers 404 for now. */
    gone: new Set<string>(),
    /** Terminals whose screen answers 503 for now: there, but not readable. */
    unreadable: new Set<string>(),
    /** While set, the terminal discovery (`/api/agents`) answers this
     * status, with a server's raw words. */
    discoveryFails: null as number | null,
    /** What the discovery lists when set; else every terminal, live. */
    listed: null as unknown[] | null,
    guard: (address: string) => guardOfTurn(turns.get(address) ?? 0),
    guardAfter: guardOfTurn,
    conflicts: () => [...host.actions, ...host.deliveries].filter((sent) => sent.status === 409).length,
    /** Answer every held reload with the screen as it is now, and hold no
     * more of them. With an address: only that terminal's held reloads, and
     * the holding goes on. */
    releaseSnapshots(address?: string) {
      if (address === undefined) host.holdingSnapshots = false;
      snapshots.release(address);
    },
    /** Answer one held reload of `address`, the one whose request arrived
     * first or last; the others stay held. */
    releaseSnapshot(address: string, one: "oldest" | "newest") {
      snapshots.release(address, one);
    },
    /** Somebody else acts on `address`: its screen moves, and its guard. */
    actElsewhere(address: string) {
      turns.set(address, (turns.get(address) ?? 0) + 1);
    },
    releaseActions() {
      host.holdingActions = false;
      answers.release();
    },
    async fetch(url: string, init: RequestInit = {}) {
      if (host.networkOffline) {
        throw new TypeError("Failed to fetch (offline)");
      }
      const { pathname } = new URL(url, "http://console.test");
      if (pathname === "/api/agents") {
        if (host.discoveryFails !== null) {
          return answer(host.discoveryFails, { error: "herdr-core: connection refused (os error 111)" });
        }
        const agents = host.listed ?? addresses.map((address) => discoveredTerminal(address));
        return answer(200, { agents, count: agents.length });
      }
      const [, address, endpoint, rest = ""] =
        /^\/api\/agents\/([^/]+)\/([a-z]+)((?:\/[a-z0-9]+)*)$/.exec(pathname) ?? [];
      const turn = turns.get(decodeURIComponent(address ?? ""));
      if (turn === undefined) return answer(404, { error: "no such terminal" });
      if (endpoint === "snapshot") {
        const read = () => {
          if (host.gone.has(address)) return answer(404, { error: "terminal not found" });
          if (host.unreadable.has(address)) {
            host.timeline.push(`snapshot of ${address} -> 503`);
            return answer(503, { error: "terminal host unavailable" });
          }
          return answer(
            200,
            host.snapshotFor?.(address, turns.get(address) ?? 0) ??
              snapshotOf(address, turns.get(address) ?? 0),
            () => host.timeline.push(`snapshot of ${address} read`),
          );
        };
        const readOnArrival = host.answeringOnArrival ? read() : null;
        if (host.holdingSnapshots) {
          await snapshots.wait(address, init.signal);
          host.timeline.push(`reload of ${address} released`);
        }
        return readOnArrival ?? read();
      }
      if (endpoint === "queue") {
        const items = queues.get(address) ?? [];
        const waiting = items.filter((item) => item.status === "queued");
        const edited = init.method === "PATCH" ? /^\/(\d+)$/.exec(rest) : null;
        if (edited) {
          const item = items.find((queued) => queued.id === Number(edited[1]));
          if (item === undefined) return answer(404, { error: "no such queue item" });
          item.text = (JSON.parse(String(init.body)) as { text: string }).text;
          item.revision += 1;
          host.timeline.push(`PATCH ${address} queue item ${item.id}`);
          const saved = answer(200, { item: { ...item } });
          if (host.holdingActions) await answers.wait(address, init.signal);
          return saved;
        }
        if (init.method !== "POST") {
          const listed = answer(200, { address, count: waiting.length, queued_count: waiting.length, items: waiting });
          if (host.holdingQueueLists) await lists.wait(address, init.signal);
          return listed;
        }
        const promoted = /^\/(\d+)\/promote$/.exec(rest);
        const request: QueueDelivery | null =
          rest === "" ? "dispatch" : rest === "/drain" ? "drain" : promoted ? "promote" : null;
        if (request === null) return answer(404, { error: "no such queue request" });
        const body = JSON.parse(String(init.body ?? "{}")) as (typeof host.deliveries)[number]["body"];
        if (host.keyTakenElsewhere && request === "dispatch" && body.key !== undefined) {
          host.keyTakenElsewhere = false;
          keys.set(body.key, {
            address,
            mode: "auto",
            text: "a prompt sent from elsewhere",
            item: queueItemOf(address, 999, "a prompt sent from elsewhere"),
          });
        }
        if (host.nextQueueError && request === "dispatch") {
          const err = host.nextQueueError;
          host.nextQueueError = null;
          host.deliveries.push({ address, request, body, status: err.status });
          host.timeline.push(`POST ${address} queue dispatch -> ${err.status}`);
          return answer(err.status, err.body);
        }
        const kept = request === "dispatch" && body.key !== undefined ? keys.get(body.key) : undefined;
        if (kept !== undefined) {
          const replay = kept.address === address && kept.mode === body.mode && kept.text === (body.text ?? "");
          host.deliveries.push({ address, request, body, status: replay ? 200 : 409 });
          host.timeline.push(`POST ${address} queue ${request} -> ${replay ? "200 replayed" : "409 key"}`);
          if (!replay) {
            return answer(409, {
              error: `idempotency key ${JSON.stringify(body.key)} already used for item ${kept.item.id} on terminal ${kept.address} (mode ${kept.mode})`,
            });
          }
          if (host.holdingActions) await answers.wait(address, init.signal);
          return answer(200, {
            item: kept.item,
            replayed: true,
            dispatched: kept.item.status === "delivered",
            delivery: null,
            interrupt: null,
          });
        }
        const status = body.expected_guard !== undefined && body.expected_guard !== guardOfTurn(turn) ? 409 : 200;
        host.deliveries.push({ address, request, body, status });
        host.timeline.push(`POST ${address} queue ${request} -> ${status}`);
        if (status === 409) {
          return answer(409, {
            error: `guard_mismatch: expected ${body.expected_guard}, got ${guardOfTurn(turn)}`,
          });
        }
        if (request === "dispatch") {
          host.enqueue(address, body.text ?? "");
          if (body.key !== undefined) {
            keys.set(body.key, {
              address,
              mode: body.mode ?? "",
              text: body.text ?? "",
              item: items[items.length - 1],
            });
          }
        }
        const item =
          request === "dispatch"
            ? items[items.length - 1]
            : request === "drain"
              ? waiting[0]
              : items.find((queued) => queued.id === Number(promoted?.[1]));
        if (item === undefined) return answer(200, { drained: false, reason: "empty", item: null, delivery: null });
        // Delivered at once: the terminal's screen moves, as after an action.
        turns.set(address, turn + 1);
        item.status = "delivered";
        item.delivered_at_ms = 2;
        if (host.dropResponseAfterCommit && request === "dispatch") {
          host.dropResponseAfterCommit = false;
          host.timeline.push(`POST ${address} queue dispatch -> response lost after commit`);
          throw new TypeError("network connection lost after server commit");
        }
        if (host.holdingActions) await answers.wait(address, init.signal);
        return request === "drain"
          ? answer(200, { drained: true, reason: null, item, delivery: null })
          : answer(200, { item, replayed: false, dispatched: true, delivery: null, interrupt: null });
      }
      if (endpoint === "action" && init.method === "POST") {
        const action = JSON.parse(String(init.body)) as TuiAction;
        const expected = guardOfAction(action);
        const status = expected !== undefined && expected !== guardOfTurn(turn) ? 409 : 200;
        host.actions.push({ address, action, status });
        host.timeline.push(`POST ${address} ${action.action} -> ${status}`);
        if (status === 200) turns.set(address, turn + 1);
        if (host.holdingActions) await answers.wait(address, init.signal);
        if (status === 409) {
          return answer(409, {
            error: `guard_mismatch: expected ${expected}, got ${guardOfTurn(turn)}`,
          });
        }
        if (action.action === "send_text") {
          return answer(200, { outcome_kind: "text_sent", status: "working", turn: turn + 1 });
        }
        if (action.action === "interrupt") {
          return answer(200, {
            outcome_kind: "interrupted",
            outcome: { outcome: "stopped" },
            key_sent: "ctrl+c",
          });
        }
        return answer(200, { outcome_kind: "keys_sent", status: "idle", turn: turn + 1 });
      }
      // The events stream and everything else: not part of these tests.
      return answer(503, { error: "not served by the test host" });
    },
  };
  return host;
}

type TerminalHost = ReturnType<typeof terminalHost>;

// ---------------------------------------------------------------------------
// Mounting and driving the view
// ---------------------------------------------------------------------------

const React = await import("react");
const { createRoot } = await import("react-dom/client");
const { AgentsConsoleView } = await import("../src/components/agents/AgentsConsoleView.tsx");
const consoleHelpers = await import("../src/components/agents/agentConsoleHelpers.ts");

/** React's scheduler gives one task 5 ms before it hands the thread back. */
const SCHEDULER_FRAME_MS = 5;

function spendSchedulerFrame(): void {
  const until = performance.now() + 2 * SCHEDULER_FRAME_MS;
  while (performance.now() < until) {
    // Busy on purpose: the time has to pass inside the running task.
  }
}

interface MountedConsole {
  container: MiniElement;
  /** The terminal screen Direct Keyboard captures in. */
  viewport(): MiniElement;
  button(label: string): MiniElement;
  /** The sidebar's entry for one terminal; a click selects it. */
  terminal(address: string): MiniElement;
  field(ariaLabel: string): MiniElement;
  click(element: MiniElement): Promise<void>;
  /** A keydown inside the viewport. */
  press(key: string, modifiers?: { ctrlKey?: boolean; shiftKey?: boolean }): Promise<MiniEvent>;
  /** Replace a field's text, as typing does. */
  type(element: MiniElement, text: string): Promise<void>;
  /** Navigate away from the console, as a route change that is no click does
   * (a request that came back, a timer). `inCommit` runs in the layout phase
   * of the commit that removes the console: its DOM is gone and its layout
   * cleanups have run, its passive cleanups have not. The commit then outlasts
   * the scheduler's frame, as rendering the next page does, so React hands the
   * thread back before the passive cleanups: whatever `inCommit` let loose
   * runs in exactly that gap. */
  leave(inCommit: () => void): Promise<void>;
  unmount(): Promise<void>;
}

/** What the page hands the console besides its terminal host: the log's
 * agents (`/api/fleet`), and where an agent with no terminal here opens. */
interface ConsoleContext {
  fleet?: FleetRead;
  onOpenAgent?: (sessionId: string) => void;
  role?: { kind: "operator" } | { kind: "viewer"; expiresAtMs: number };
  authSession?: AuthSessionInfo | null;
  /** How the selected terminal's live screen fares. `unavailable` (the
   * default): the xterm boot fails — node cannot load its stylesheet — so the
   * panel falls back and the console's guarded composer is the input, which
   * is what most tests here drive. `connecting`: MiniDom lacks the browser
   * capabilities the boot needs, so the interactive terminal stays
   * connecting and stays the input (no composer). */
  liveTerminal?: "unavailable" | "connecting";
}

/** The browser capabilities `AgentObserveViewport` gates its xterm boot on
 * that MiniDom does not provide by itself. */
const BOOT_CAPABILITIES = {
  ResizeObserver: class {
    observe(): void {}
    disconnect(): void {}
  },
  requestAnimationFrame: (callback: () => void) => setTimeout(callback, 0),
};

function setBootCapabilities(present: boolean): void {
  for (const [name, value] of Object.entries(BOOT_CAPABILITIES)) {
    if (present) {
      Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
    } else {
      delete (globalThis as Record<string, unknown>)[name];
    }
  }
}

/** Wait until a failed live-screen boot has reached the panel: no live
 * layer is left mounted (none mounts at all for an exited terminal). */
async function liveScreenSettled(container: MiniElement): Promise<void> {
  for (let turn = 0; turn < 200; turn += 1) {
    if (container.findAll((element) => element.hasAttribute("data-observe-layer")).length === 0) return;
    await new Promise<void>((resolve) => setTimeout(resolve, 5));
  }
  throw new Error("the live screen never fell back");
}

/** Render the console for `address` and wait for its first screen. */
async function mountConsole(
  host: TerminalHost,
  address: string | null,
  context: ConsoleContext = {},
): Promise<MountedConsole> {
  Object.defineProperty(globalThis, "fetch", { value: host.fetch, configurable: true, writable: true });
  const liveTerminal = context.liveTerminal ?? "unavailable";
  setBootCapabilities(liveTerminal === "unavailable");
  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);

  // The console's passive cleanups stop its polling; the first of them marks
  // the moment they ran.
  const removeListener = document.removeEventListener.bind(document);
  let cleanupMarked = false;
  document.removeEventListener = (type, listener, options) => {
    if (type === "visibilitychange" && !cleanupMarked) {
      cleanupMarked = true;
      host.timeline.push("passive cleanup");
    }
    removeListener(type, listener, options);
  };

  let hide: (inCommit: () => void) => void = () => undefined;
  function Shell() {
    const [selected, setSelected] = React.useState<string | null>(address);
    const [leaving, setLeaving] = React.useState<{ inCommit: () => void } | null>(null);
    hide = (inCommit) => setLeaving({ inCommit });
    React.useLayoutEffect(() => {
      if (!leaving) return;
      leaving.inCommit();
      spendSchedulerFrame();
    }, [leaving]);
    return leaving
      ? null
      : React.createElement(AgentsConsoleView, {
          role: context.role ?? { kind: "operator" },
          selectedAddress: selected,
          onSelectAddress: setSelected,
          fleet: context.fleet,
          onOpenAgent: context.onOpenAgent,
          authSession: context.authSession ?? null,
        });
  }

  root.render(React.createElement(Shell));
  await settle();
  if (liveTerminal === "unavailable" && address !== null) await liveScreenSettled(container);

  const mounted: MountedConsole = {
    container,
    viewport: () =>
      container.find("terminal screen", (element) => element.getAttribute("role") === "group"),
    button: (label) =>
      container.find(
        `button "${label}"`,
        (element) => element.nodeName === "BUTTON" && element.textContent.trim() === label,
      ),
    terminal: (name) =>
      container.find(
        `terminal "${name}" in the sidebar`,
        (element) =>
          element.nodeName === "BUTTON" &&
          element.parentNode?.nodeName === "LI" &&
          element.textContent.includes(`worker-${name}`),
      ),
    field: (ariaLabel) =>
      container.find(
        `field "${ariaLabel}"`,
        (element) => element.getAttribute("aria-label") === ariaLabel,
      ),
    async click(element) {
      if (element.hasAttribute("disabled")) throw new Error("click: the control is disabled");
      fire(element, "click", { button: 0, relatedTarget: null, movementX: 0, movementY: 0 });
      await settle();
    },
    async press(key, modifiers = {}) {
      const event = fire(mounted.viewport(), "keydown", { key, ...modifiers });
      await settle();
      return event;
    },
    async type(element, text) {
      element.value = text;
      fire(element, "input");
      await settle();
    },
    async leave(inCommit) {
      hide(inCommit);
      await settle();
    },
    async unmount() {
      root.unmount();
      await settle();
      document.body.removeChild(container);
      document.removeEventListener = removeListener;
      setBootCapabilities(false);
    },
  };
  return mounted;
}

// ---------------------------------------------------------------------------
// The tests
// ---------------------------------------------------------------------------

const REFRESH = "刷新";
const INTERRUPT = "中断";
/** The streamlined workbench's single draft and unified send button. */
const DRAFT_LABEL = "给代理的指令";
const SEND_BUTTON = "发送";
const QUEUE_DRAIN = "立即发送下一条";
const QUEUE_PROMOTE = "立即发送";

/** The banner, and the reason on every control it disables: why nothing
 * guarded is sent, and both ways back. */
const STALE_AFTER_ACTION =
  /^上一个动作之后的屏幕快照尚未刷新成功，现有 Guard 属于动作之前的屏幕：带 Guard 的动作未发送。请等待下一次快照刷新，或点击「刷新」后重试。$/;

const interrupts = (host: TerminalHost) =>
  host.actions.filter((sent) => sent.action.action === "interrupt");
/** What the console says in its regions of one ARIA role, in document order:
 * `alert` is a failed composer action, `status` a dispatch/action result. */
const said = (view: MountedConsole, role: "alert" | "status") =>
  view.container
    .findAll((element) => element.getAttribute("role") === role && !element.hasAttribute("data-attach-notice"))
    .map((element) => element.textContent);
/** The guard the workbench's guarded controls are bound to right now, or
 * null while it withholds one. */
const boundGuard = (view: MountedConsole): string | null => {
  const holders = view.container.findAll((element) => element.hasAttribute("data-bound-guard"));
  assert.ok(holders.length <= 1, "one workbench");
  return holders[0]?.getAttribute("data-bound-guard") ?? null;
};
/** True when `control` is disabled and says the guard is stale as its reason. */
const disabledAsStale = (control: MiniElement) =>
  control.hasAttribute("disabled") && STALE_AFTER_ACTION.test(control.getAttribute("title") ?? "");
/** The `send_keys` POSTs that carried exactly `keys`. */
const chords = (host: TerminalHost, ...keys: string[]) =>
  host.actions.filter(
    (sent) => sent.action.action === "send_keys" && sent.action.keys.join(" ") === keys.join(" "),
  );

/** All rendered unified Stop / Interrupt buttons. */
function stopButtons(view: MountedConsole): MiniElement[] {
  return view.container.findAll(
    (element) => element.nodeName === "BUTTON" && element.hasAttribute("data-composer-stop"),
  );
}

/** The unified Stop / Interrupt button (`data-composer-stop="true"`). */
function stopButton(view: MountedConsole): MiniElement {
  return view.container.find(
    "unified composer stop button",
    (element) => element.nodeName === "BUTTON" && element.hasAttribute("data-composer-stop"),
  );
}

/** The unified send button, stable across its `发送中…` submitting label. */
function sendButton(view: MountedConsole): MiniElement {
  return view.container.find(
    "unified composer send button",
    (element) => element.nodeName === "BUTTON" && element.hasAttribute("data-composer-send"),
  );
}

/** A rendered TUI choice button, addressed by its exact `aria-label`
 * (the visible text also carries the `[n]` / ❯ prefixes). */
function choiceButton(view: MountedConsole, label: string): MiniElement {
  return view.container.find(
    `choice "${label}"`,
    (element) =>
      element.nodeName === "BUTTON" && element.getAttribute("aria-label") === label,
  );
}

/** One of the console's two `role="radiogroup"` controls by its aria-label. */
function radioGroup(view: MountedConsole, ariaLabel: string): MiniElement {
  return view.container.find(
    `radiogroup "${ariaLabel}"`,
    (element) =>
      element.getAttribute("role") === "radiogroup" &&
      element.getAttribute("aria-label") === ariaLabel,
  );
}

/** A radio button inside a radiogroup by its `data-radio-value`. */
function radioByValue(group: MiniElement, value: string): MiniElement {
  return group.find(
    `radio "${value}"`,
    (element) =>
      element.getAttribute("role") === "radio" &&
      element.getAttribute("data-radio-value") === value,
  );
}

/** React assigns `tabIndex` as a property in the Mini-DOM (an expando);
 * fall back to the attribute if a build sets it that way. */
function tabIndexOf(element: MiniElement): number {
  const property = (element as unknown as { tabIndex?: unknown }).tabIndex;
  if (typeof property === "number") return property;
  const attribute = element.getAttribute("tabindex");
  return attribute === null ? -1 : Number(attribute);
}

/** The textarea the unified composer drafts into. */
function draftField(view: MountedConsole): MiniElement {
  return view.field(DRAFT_LABEL);
}

test("a Ctrl+C queued behind a reload reaches nobody once the console's unmount has committed", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...footerMenuSnapshot(address, turn, 3),
    agent_status: "working",
  });
  const view = await mountConsole(host, "t1");

  // A choice action goes out; the reload of the screen it left is still on its way.
  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [{ action: "send_keys", keys: ["1", "enter"], expected_guard: host.guardAfter(0) }],
  );
  assert.equal(host.heldSnapshots, 1, "the choice action's reload is held");

  // Unified Stop is clicked while that reload is held: it queues on the action chain.
  await view.click(stopButton(view));
  assert.equal(host.actions.length, 1, "and holds Stop back until the reload lands");

  // The operator leaves. The reload lands after the commit that removed the
  // viewport and before the console's passive cleanups.
  const viewport = view.viewport();
  await view.leave(() => {
    assert.equal(viewport.isConnected, false, "the commit has removed the viewport");
    host.timeline.push("unmount committed");
    host.releaseSnapshots();
  });

  assert.deepEqual(
    host.timeline.slice(host.timeline.indexOf("unmount committed")),
    ["unmount committed", "reload of t1 released", "snapshot of t1 read", "passive cleanup"],
    "the reload was answered and read inside the window, and nothing was sent in it",
  );
  assert.deepEqual(interrupts(host), [], "no interrupt reaches the terminal the operator left");
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a choice waiting behind a reload is not sent once the console's unmount has committed", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");

  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "the second choice waits behind the first reload");

  await view.leave(() => {
    host.timeline.push("unmount committed");
    host.releaseSnapshots();
  });

  assert.deepEqual(
    host.timeline.slice(host.timeline.indexOf("unmount committed")),
    ["unmount committed", "reload of t1 released", "snapshot of t1 read", "passive cleanup"],
    "the choice's turn came inside the window, and it was not sent",
  );
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a choice waiting behind a reload is not sent once the operator has selected another terminal", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) => (address === "t1" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");

  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "the second choice waits behind the reload");

  // The operator selects t2, whose first screen is still on its way when
  // t1's reload lands and the queued choice's turn comes.
  await view.click(view.terminal("t2"));
  assert.equal(host.heldSnapshots, 2, "t1's reload and t2's first screen");
  host.releaseSnapshots("t1");
  await settle();
  assert.equal(host.heldSnapshots, 1, "t2's screen is still held");
  assert.deepEqual(
    host.actions.map((sent) => sent.address),
    ["t1"],
    "the choice clicked for t1 reaches neither terminal",
  );

  host.releaseSnapshots();
  await settle();
  assert.equal(boundGuard(view), host.guardAfter(0), "t2's screen is on show");
  assert.equal(host.actions.length, 1);
  await view.unmount();
});

test("a choice waiting behind a reload stays unsent when the operator selects another terminal and comes back", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) => (address === "t1" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");

  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "the second choice waits behind the reload");

  // t1 -> t2 -> t1, each a selection of its own, while t1's reload is out.
  // The queued choice was clicked in a selection that has ended.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.equal(host.actions.length, 1);

  // The reload lands with t1 selected again, and the choice's turn comes.
  host.timeline.push("back on t1");
  host.releaseSnapshots();
  await settle();
  assert.deepEqual(chords(host, "2", "enter"), [], "the choice from the ended selection is not sent");
  assert.equal(host.actions.length, 1);
  assert.ok(
    host.timeline.slice(host.timeline.indexOf("back on t1")).includes("snapshot of t1 read"),
    "t1's screen was reloaded with t1 selected",
  );
  assert.equal(boundGuard(view), host.guardAfter(1), "and is on show");

  // Choices are free again in this selection, and clicking Option 2 now sends on G1.
  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false);
  await view.click(option2);
  assert.deepEqual(chords(host, "2", "enter"), [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a guarded choice waiting behind a reload that fails is not sent on the guard from before the action", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...footerMenuSnapshot(address, turn, 3),
    agent_status: "working",
  });
  const view = await mountConsole(host, "t1");

  // Link 0 moves the guard; Option 2 queues behind its held reload.
  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  assert.equal(host.guard("t1"), host.guardAfter(1));
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "Option 2 waits behind Option 1's reload");
  assert.equal(choiceButton(view, "Option 2").hasAttribute("disabled"), true, "and the composer with it");

  // The reload fails: the console still holds the guard from before Option 1.
  host.unreadable.add("t1");
  host.releaseSnapshots();
  await settle();
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"), "the reload was answered 503");
  assert.deepEqual(chords(host, "2", "enter"), [], "Option 2 is not sent on the old guard");
  assert.equal(host.conflicts(), 0, "so there is no 409");
  assert.equal(host.actions.length, 1);
  assert.equal(stopButton(view).hasAttribute("disabled"), false, "Stop remains available without a screen check");
  assert.equal(said(view, "alert").length, 1, "and says why nothing guarded was sent");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);

  // While the screen stays unreadable the old guard is withheld and guarded choices are disabled.
  assert.equal(boundGuard(view), null);
  assert.ok(disabledAsStale(choiceButton(view, "Option 2")), "Option 2 cannot be clicked again");

  // What reads no screen is not held back: single-click Stop interrupts, and is taken.
  await view.click(stopButton(view));
  assert.deepEqual(interrupts(host), [
    { address: "t1", action: { action: "interrupt", timeout_ms: 5_000 }, status: 200 },
  ]);
  assert.equal(host.guard("t1"), host.guardAfter(2));

  // Its reload failed too, so the guard is still withheld and the alert stays.
  // Once readable and refreshed, the alert clears and Option 2 binds guardAfter(2).
  assert.equal(host.timeline.filter((entry) => entry === "snapshot of t1 -> 503").length, 2);
  assert.equal(said(view, "alert").length, 1);
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), [], "the refresh cleared the alert");
  assert.equal(boundGuard(view), host.guardAfter(2));
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(chords(host, "2", "enter"), [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(2) },
      status: 200,
    },
  ]);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("auto dispatch, drain and promote omit the removed expected_guard switch and never attach guard fields", async () => {
  const host = terminalHost(["t1"]);
  host.enqueue("t1", "first queued prompt");
  const view = await mountConsole(host, "t1");

  assert.equal(
    view.container.findAll((el) => el.textContent.includes("仅画面未变时送达")).length,
    0,
    "Guard switch is removed from composer",
  );

  // Even when a previous reload fails, plain auto dispatch, drain and promote remain enabled without a screen guard.
  host.unreadable.add("t1");
  await view.click(view.button(QUEUE_DRAIN));
  assert.deepEqual(host.deliveries[0], {
    address: "t1",
    request: "drain",
    body: {},
    status: 200,
  });

  host.enqueue("t1", "second queued prompt");
  await view.click(view.button(REFRESH));
  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  await view.click(view.button(QUEUE_PROMOTE));
  assert.deepEqual(host.deliveries[1], {
    address: "t1",
    request: "promote",
    body: {},
    status: 200,
  });

  await view.type(view.field(DRAFT_LABEL), "run the tests");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 3);
  assert.equal(host.deliveries[2].status, 200);
  assert.equal(host.deliveries[2].body.mode, "auto");
  assert.equal(Object.prototype.hasOwnProperty.call(host.deliveries[2].body, "expected_guard"), false);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue request that delivers at once outdates the guard like an action: no guarded choice on it once its reload fails", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "run the tests");

  // An auto dispatch delivers at once and moves the screen; the reload behind it is answered 503.
  host.unreadable.add("t1");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));

  // Guarded choices would carry the guard from before the delivery: disabled with the reason.
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);
  assert.ok(disabledAsStale(choiceButton(view, "Option 2")));
  assert.deepEqual(host.actions, []);

  host.unreadable.delete("t1");
  await view.click(view.button(REFRESH));
  assert.deepEqual(said(view, "alert"), []);
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);

  // A second delivery, its reload still on its way: Option 2 is refused client-side until reload lands.
  await view.type(view.field(DRAFT_LABEL), "and again");
  host.holdingSnapshots = true;
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.guard("t1"), host.guardAfter(3));
  assert.deepEqual(said(view, "alert"), []);
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "no choice on the guard from before the delivery");
  assert.match(said(view, "alert")[0], STALE_AFTER_ACTION);

  host.releaseSnapshots();
  await settle();
  assert.deepEqual(said(view, "alert"), []);
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions[1], {
    address: "t1",
    action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(3) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a poll that fails with no action answered since the screen was read withholds nothing", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");

  // The screen cannot be read for a while. Nobody acted on it from here, so
  // the guard held is still the newest one this console can know.
  host.unreadable.add("t1");
  await view.click(view.button(REFRESH));
  assert.ok(host.timeline.includes("snapshot of t1 -> 503"));
  assert.deepEqual(said(view, "alert"), [], "no stale-guard alert");
  assert.equal(boundGuard(view), host.guardAfter(0));
  assert.equal(choiceButton(view, "Option 2").hasAttribute("disabled"), false);

  // A guarded choice goes out on it, and the server takes it.
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(0) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a queue dispatch sent right after coming back to a terminal waits for its screen: the screen of the selection before binds nothing", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "run the tests");

  // t1 -> t2 -> t1 with every screen still on its way: the render has no
  // screen for t1, though one was fetched in the selection that ended.
  host.holdingSnapshots = true;
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.doesNotMatch(view.container.textContent, /guard 0x/, "no screen is on show");
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(host.deliveries, [], "nothing is delivered to a terminal whose screen is not known");
  assert.deepEqual(said(view, "alert"), ["终端快照尚未就绪关闭"]);

  // Its screen lands, and the same dispatch goes out.
  host.releaseSnapshots();
  await settle();
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  await view.unmount();
});

test("a screen answered late, after its terminal was left and selected again, lands nowhere: nothing guarded leaves on its guard", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) => (address === "t1" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "first prompt");

  // A dispatch is delivered at once: guard 0 -> 1. The reload behind it reads guard 1, and is late.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.equal(host.heldSnapshots, 1, "the reload behind the dispatch, holding guard 1");

  // t1 -> t2 -> t1. Meanwhile somebody else acts on t1: guard 1 -> 2. The
  // first screen of the new selection reads guard 2, and is on its way too.
  await view.click(view.terminal("t2"));
  host.actElsewhere("t1");
  await view.click(view.terminal("t1"));
  assert.equal(host.guard("t1"), host.guardAfter(2));
  assert.equal(host.heldSnapshots, 2, "the late reload, and this selection's first screen");
  await view.type(view.field(DRAFT_LABEL), "second prompt");

  // The late answer arrives first, with t1 selected: same address, another selection.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.heldSnapshots, 1, "this selection's screen is still out");
  assert.equal(boundGuard(view), null, "the late guard binds nothing");
  assert.equal(
    view.container.findAll((el) => el.hasAttribute("data-choice-index")).length,
    0,
    "late choices do not render",
  );
  // Ctrl+Enter while no screen is ready does not dispatch on stale screen.
  fire(view.field(DRAFT_LABEL), "keydown", { key: "Enter", ctrlKey: true });
  await settle();
  assert.equal(host.deliveries.length, 1, "no dispatch leaves on the late guard");
  assert.deepEqual(host.actions, []);
  assert.equal(host.conflicts(), 0);

  // The screen of this selection lands: guard 2 is bound, Option 2 uses guard 2, and dispatch follows.
  host.releaseSnapshots();
  await settle();
  assert.equal(boundGuard(view), host.guardAfter(2));
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(2) },
      status: 200,
    },
  ]);
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].body.text, "second prompt");
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(host.conflicts(), 0, "no request ever carried a guard the terminal had left");
  await view.unmount();
});

test("a failed reload answered late, after its terminal was left and selected again, says nothing in the new selection", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) => (address === "t1" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");
  await view.type(view.field(DRAFT_LABEL), "first prompt");

  // A dispatch is delivered at once. The reload behind it finds the screen
  // unreadable, and its 503 is late; the screen reads again right after.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  host.unreadable.add("t1");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.timeline.filter((entry) => entry === "snapshot of t1 -> 503").length, 1);
  host.unreadable.delete("t1");

  // t1 -> t2 -> t1: the new selection waits for its own first screen.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.equal(host.heldSnapshots, 2, "the late 503, and this selection's first screen");
  assert.match(view.container.textContent, /加载中…/);

  // The late 503 arrives first. The new selection is still loading.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.timeline.filter((entry) => entry === "reload of t1 released").length, 1, "the 503 was answered");
  assert.match(view.container.textContent, /加载中…/, "still loading");
  assert.doesNotMatch(view.container.textContent, /terminal host unavailable/, "the late failure is not on show");
  assert.deepEqual(said(view, "alert"), []);

  // Its own screen lands and is shown, and a guarded choice goes out on it.
  host.releaseSnapshots();
  await settle();
  assert.equal(boundGuard(view), host.guardAfter(1));
  assert.doesNotMatch(view.container.textContent, /加载中…|terminal host unavailable/);
  assert.deepEqual(said(view, "alert"), []);
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions, [
    {
      address: "t1",
      action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(1) },
      status: 200,
    },
  ]);
  await view.unmount();
});

test("a poll answered after a later reload has landed does not put its older screen and guard back", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");

  // A poll reads the screen at guard 0, and its answer is late.
  host.holdingSnapshots = true;
  host.answeringOnArrival = true;
  await view.click(view.button(REFRESH));
  assert.equal(host.heldSnapshots, 1, "the poll, holding guard 0");

  // Option 1 moves the guard to 1. Its reload starts after the poll and reads guard 1 first.
  await view.click(choiceButton(view, "Option 1"));
  assert.equal(host.guard("t1"), host.guardAfter(1));
  assert.equal(host.heldSnapshots, 2, "the poll, and the choice's reload");
  host.releaseSnapshot("t1", "newest");
  await settle();
  assert.equal(boundGuard(view), host.guardAfter(1));

  // The poll's answer arrives now, in the same selection: an older screen.
  // It replaces nothing, and withholds nothing.
  host.releaseSnapshot("t1", "oldest");
  await settle();
  assert.equal(host.heldSnapshots, 0);
  assert.equal(boundGuard(view), host.guardAfter(1), "guard 1 is still bound");
  assert.deepEqual(said(view, "alert"), []);

  // The next choice goes out on guard 1, and the terminal takes it.
  host.releaseSnapshots();
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(
    host.actions.map((sent) => [guardOfAction(sent.action), sent.status]),
    [
      [host.guardAfter(0), 200],
      [host.guardAfter(1), 200],
    ],
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("an action or a queue dispatch answered after its terminal was left and selected again reports nothing in the new selection", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.snapshotFor = (address, turn) => (address === "t1" ? footerMenuSnapshot(address, turn, 3) : null);
  const view = await mountConsole(host, "t1");

  // Option 2 is taken (guard 0 -> 1) and its answer is late: t1 -> t2 -> t1
  // meanwhile. The new selection reads the screen the choice left.
  host.holdingActions = true;
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.equal(boundGuard(view), host.guardAfter(1));

  // The answer arrives with t1 selected again: it is not reported here.
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's choice");
  assert.deepEqual(said(view, "alert"), []);
  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(
    host.actions.map((sent) => [guardOfAction(sent.action), sent.status]),
    [
      [host.guardAfter(0), 200],
      [host.guardAfter(1), 200],
    ],
  );
  assert.deepEqual(said(view, "status"), ["已发送按键 · 第 2 轮 · 空闲"], "this selection's own choice is reported");

  // The same for a queue dispatch that is delivered at once (guard 2 -> 3).
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  assert.deepEqual(said(view, "status"), [], "a new selection starts with nothing to report");
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's dispatch");
  assert.deepEqual(said(view, "alert"), []);

  await view.click(choiceButton(view, "Option 2"));
  assert.deepEqual(host.actions[2], {
    address: "t1",
    action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(3) },
    status: 200,
  });
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue list answered late, after its terminal was left and selected again, is not the new selection's queue", async () => {
  const host = terminalHost(["t1", "t2"]);
  host.enqueue("t1", "prompt-alpha");
  const view = await mountConsole(host, "t1");
  const shows = (text: string) => view.container.textContent.includes(text);
  assert.ok(shows("prompt-alpha"));

  // A dispatch is answered; the queue reload behind it reads the queue as it
  // is then, one item waiting, and its answer is late.
  await view.type(view.field(DRAFT_LABEL), "delivered at once");
  host.holdingQueueLists = true;
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.heldQueueLists, 1, "the reload behind the dispatch");

  // t1 -> t2 -> t1, and a second item is queued meanwhile. The new
  // selection's own read of the queue holds both, and is on its way too.
  await view.click(view.terminal("t2"));
  host.enqueue("t1", "prompt-beta");
  await view.click(view.terminal("t1"));
  assert.equal(host.heldQueueLists, 2, "the late reload, and this selection's first read");
  assert.ok(!shows("prompt-alpha"), "the new selection has no queue yet");

  // The late list arrives first: it is the queue of a selection that ended.
  host.releaseQueueLists("t1", "oldest");
  await settle();
  assert.equal(host.heldQueueLists, 1);
  assert.ok(!shows("prompt-alpha"), "the late list is not shown as this selection's queue");

  host.releaseQueueLists();
  await settle();
  assert.ok(shows("prompt-alpha") && shows("prompt-beta"), "its own read is: both items");
  await view.unmount();
});

test("the composer takes one action at a time while its answer is held: two clicks are one send (R2)", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...footerMenuSnapshot(address, turn, 2),
    agent_status: "working",
  });
  const view = await mountConsole(host, "t1");

  // Hold the action ANSWER (not a reload): the choice reaches the host and the composer is busy.
  host.holdingActions = true;
  await view.click(choiceButton(view, "Option 1"));
  assert.equal(host.actions.length, 1, "the action reached the host once");
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.actions[0].status, 200);

  // Another choice and unified Stop are both disabled while in flight; raw clicks add nothing.
  const option2 = choiceButton(view, "Option 2");
  const stopBtn = stopButton(view);
  assert.equal(option2.hasAttribute("disabled"), true, "choices are disabled while in flight");
  assert.equal(stopBtn.hasAttribute("disabled"), true, "Stop is disabled while in flight");
  assert.equal(stopBtn.textContent.trim(), "中断中…");
  fire(option2, "click", { button: 0 });
  fire(stopBtn, "click", { button: 0 });
  await settle();
  assert.equal(host.actions.length, 1, "the raw clicks added no second action");

  host.releaseActions();
  await settle();
  await settle();
  assert.deepEqual(
    host.actions.map((sent) => [sent.action.action, sent.status]),
    [["send_keys", 200]],
    "the choice was submitted once, and nothing else was sent",
  );
  assert.equal(stopButton(view).hasAttribute("disabled"), false, "Stop is free again");
  assert.equal(stopButton(view).textContent.trim(), INTERRUPT);
  assert.equal(choiceButton(view, "Option 2").hasAttribute("disabled"), false);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

// ---------------------------------------------------------------------------
// Review R7: a spent idempotency key, and an answer that clears a newer draft
// ---------------------------------------------------------------------------

const QUEUE_EDIT = "编辑";
const QUEUE_SAVE = "保存";
/** The idempotency key the workbench holds for its next dispatch. The view
 * makes every key itself and names it as a data attribute; no field shows it. */
const heldKey = (view: MountedConsole): string =>
  view.container
    .find("the workbench's held key", (element) => element.hasAttribute("data-queue-key"))
    .getAttribute("data-queue-key") ?? "";
/** The keys the queue dispatches reached the host with, in arrival order. */
const dispatchKeys = (host: TerminalHost) => host.deliveries.map((sent) => sent.body.key);

test("a queue dispatch answered after its terminal was left and selected again has spent its key: the next draft leaves under a fresh one", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  // Draft #1 is dispatched under K1 and delivered; its answer is late.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.equal(typeof k1, "string");
  assert.equal(heldKey(view), k1, "the composer holds the key it sent");

  // t1 -> t2 -> t1, then the answer: it is the earlier selection's, and says
  // nothing here. The key it answers for is spent all the same.
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), [], "no result of the earlier selection's dispatch");
  assert.deepEqual(said(view, "alert"), []);
  assert.equal(view.field(DRAFT_LABEL).value, "first prompt", "the draft on show is not the late answer's to clear");
  assert.notEqual(heldKey(view), k1, "the spent key is no longer held");

  // Draft #2, a different one, is its own request: a key of its own, taken.
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.body.text, sent.status]),
    [
      ["first prompt", 200],
      ["second prompt", 200],
    ],
  );
  const [, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1, "draft #2 does not leave under draft #1's key");
  assert.equal(host.conflicts(), 0, "no 409");
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#2 已送达关闭"]);
  assert.equal(view.field(DRAFT_LABEL).value, "", "its own answer clears its own draft");
  assert.ok(![k1, k2].includes(heldKey(view)), "and its key is spent in turn");
  await view.unmount();
});

test("a different draft dispatched before the earlier dispatch is answered does not leave under its key either", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));

  // No answer for K1 yet: whether the server kept it is not known here. It
  // was sent as draft #1, so draft #2 gets a key of its own as it leaves.
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  assert.equal(host.deliveries.length, 2);
  const [, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1);
  assert.deepEqual(host.deliveries[1].body.text, "second prompt");
  assert.equal(host.deliveries[1].status, 200);
  assert.equal(heldKey(view), k2, "the composer shows the key that left");

  // Both answers land, the late one first: one result, of this selection's
  // dispatch, and neither key is held any more.
  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0, "no 409");
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#2 已送达关闭"]);
  assert.equal(view.field(DRAFT_LABEL).value, "");
  assert.ok(![k1, k2].includes(heldKey(view)));
  await view.unmount();
});

test("a dispatch sent again unchanged before its answer is the same request under the same key: a replay, one delivery", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "first prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  await view.click(view.terminal("t2"));
  await view.click(view.terminal("t1"));

  // The draft is as it was sent and nothing says it arrived: sending it again
  // is the retry an idempotency key is for.
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1]);
  assert.deepEqual(
    host.timeline.filter((entry) => entry.startsWith("POST t1 queue")),
    ["POST t1 queue dispatch -> 200", "POST t1 queue dispatch -> 200 replayed"],
  );
  assert.equal(host.guard("t1"), host.guardAfter(1), "delivered once");

  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(said(view, "alert"), []);
  assert.deepEqual(said(view, "status"), ["#1 已送达 · 重复提交已合并关闭"]);
  assert.notEqual(heldKey(view), k1, "answered, the key is spent");
  await view.unmount();
});

test("the same words dispatched to another terminal are another request: a key of their own, no 409", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");

  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(view.button(SEND_BUTTON));
  await view.click(view.terminal("t2"));
  await liveScreenSettled(view.container);
  assert.equal(view.field(DRAFT_LABEL).value, "", "t1's draft is isolated and does not leak into t2");
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  await view.click(view.button(SEND_BUTTON));

  const [k1, k2] = dispatchKeys(host);
  assert.notEqual(k2, k1);
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.address, sent.status]),
    [
      ["t1", 200],
      ["t2", 200],
    ],
  );
  host.releaseActions();
  await settle();
  assert.equal(host.conflicts(), 0);
  assert.deepEqual(said(view, "alert"), []);
  await view.unmount();
});

// ---------------------------------------------------------------------------
// Review R8, Wave 3: the operator no longer types a key. Every key is the
// view's own, and a key the server refuses is never swapped behind its back.
// ---------------------------------------------------------------------------

const QUEUE_NEW_KEY = "换个编号";

test("the operator never types a key: no key field, and the same prompt asked for again is a new request under a fresh key", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  assert.deepEqual(
    view.container.findAll((element) => element.nodeName === "INPUT" && /key/i.test(element.getAttribute("aria-label") ?? "")),
    [],
    "no idempotency key field",
  );

  // Draft #1 leaves under a key of the view's own, and is taken.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.match(k1 ?? "", /^webq-/);
  assert.deepEqual(said(view, "status"), ["#1 已送达关闭"]);
  assert.notEqual(heldKey(view), k1, "taken, the key is no longer held");

  // The same words sent again are the operator asking again: a request of
  // its own, under a fresh key, delivered again.
  await view.type(view.field(DRAFT_LABEL), "first prompt");
  await view.click(view.button(SEND_BUTTON));
  const [, k2] = dispatchKeys(host);
  assert.match(k2 ?? "", /^webq-/);
  assert.notEqual(k2, k1, "a taken key is never sent again");
  assert.deepEqual(
    host.timeline.filter((entry) => entry.startsWith("POST t1 queue")),
    ["POST t1 queue dispatch -> 200", "POST t1 queue dispatch -> 200"],
  );
  assert.equal(host.guard("t1"), host.guardAfter(2), "delivered twice, as asked");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a key the server refuses is the server's 409 to say: no other key is sent in its place, and a new one is the operator's call", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");

  // The server already holds the key the draft leaves with, for another
  // request: the dispatch is refused, and nothing else is sent.
  host.keyTakenElsewhere = true;
  await view.type(view.field(DRAFT_LABEL), "second prompt");
  await view.click(view.button(SEND_BUTTON));
  const [k1] = dispatchKeys(host);
  assert.deepEqual(
    host.deliveries.map((sent) => [sent.body.key, sent.body.text, sent.status]),
    [[k1, "second prompt", 409]],
  );
  assert.equal(host.guard("t1"), host.guardAfter(0), "nothing delivered");
  const [refusal, ...others] = said(view, "alert");
  assert.match(refusal, /投递编号已被另一条占用，未发送，也不会自动重试/);
  assert.deepEqual(others, []);
  assert.equal(heldKey(view), k1, "the refused key stays until the operator replaces it");
  assert.equal(view.field(DRAFT_LABEL).value, "second prompt", "and the draft with it");

  // Sent again without a new key: the same request, the same refusal.
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1], "no other key is put in its place");

  // A new key, asked for: a key of the view's own, and the draft is delivered.
  await view.click(view.button(QUEUE_NEW_KEY));
  assert.deepEqual(said(view, "alert"), []);
  const k2 = heldKey(view);
  assert.notEqual(k2, k1);
  await view.click(view.button(SEND_BUTTON));
  assert.deepEqual(dispatchKeys(host), [k1, k1, k2]);
  assert.equal(host.deliveries[2].status, 200);
  assert.equal(host.guard("t1"), host.guardAfter(1));
  await view.unmount();
});

test("the same words typed again while their send is in flight are a new draft: the answer clears nothing", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");

  // A queue dispatch.
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.holdingActions = true;
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  await view.type(view.field(DRAFT_LABEL), "same prompt");
  host.releaseActions();
  await settle();
  assert.deepEqual(said(view, "status"), ["#1 已送达关闭"], "the dispatch is answered and reported");
  assert.equal(view.field(DRAFT_LABEL).value, "same prompt", "and the draft typed since stays");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("a queue item's editor closes on the text it saved, and stays open on one typed while the save was out", async () => {
  const host = terminalHost(["t1"]);
  host.enqueue("t1", "queued prompt");
  const view = await mountConsole(host, "t1");
  const EDITOR = "编辑队列项 #1";
  const editors = () => view.container.findAll((element) => element.getAttribute("aria-label") === EDITOR);

  // Saved and answered with nothing typed since: the editor closes.
  await view.click(view.button(QUEUE_EDIT));
  await view.type(view.field(EDITOR), "edited prompt");
  await view.click(view.button(QUEUE_SAVE));
  assert.deepEqual(host.timeline.filter((entry) => entry.startsWith("PATCH")), ["PATCH t1 queue item 1"]);
  assert.equal(editors().length, 0, "closed on the text it saved");
  assert.ok(view.container.textContent.includes("edited prompt"));

  // Saved, and more is typed before the answer: that is not the saved text.
  await view.click(view.button(QUEUE_EDIT));
  await view.type(view.field(EDITOR), "edited again");
  host.holdingActions = true;
  await view.click(view.button(QUEUE_SAVE));
  await view.type(view.field(EDITOR), "edited again, and more");
  host.releaseActions();
  await settle();
  assert.equal(editors().length, 1, "the editor stays open");
  assert.equal(view.field(EDITOR).value, "edited again, and more");
  assert.deepEqual(said(view, "status"), ["已保存队列项 #1关闭"], "the save itself is reported");
  await view.unmount();
});

// ---------------------------------------------------------------------------
// The list on a control plane with no terminals of its own
// ---------------------------------------------------------------------------

/** One agent of `/api/fleet` with the status the server derived. */
function fleetAgent(session: string, status: AgentStatus): FleetAgent {
  return {
    label: null,
    task_title: null,
    mission_name: null,
    session_id: session,
    agent_id: session.replace(/^session_/, "agent_"),
    role: session === "session_supervisor" ? "supervisor" : "worker",
    role_rank: session === "session_supervisor" ? 0 : 1,
    engine: "claude",
    live: status.kind !== "ended",
    execution_id: `exec_${session.length}`,
    started_at_ms: Date.now() - 3_600_000,
    ended_at_ms: status.kind === "ended" ? status.at_ms : null,
    // The judge's opinion, which the page of 2026-11-30 showed as
    // "等待输入": the list never reads it.
    state: "WAITING",
    state_since_ms: null,
    attention: true,
    judged_at_ms: null,
    task: null,
    judgement: null,
    status,
    delivered_task: null,
    activity: {
      current_tool: null,
      current_tool_summary: null,
      jobs: [],
      last_event_name: null,
      last_event_at_ms: null,
      turn_open: null,
      turn_at_ms: null,
      event_count: null,
      tool_calls: null,
      executions: null,
    },
  };
}

test("a control plane with no terminals of its own lists every agent of the log, the exited ones under 含已退出", async () => {
  const ago = (ms: number) => Date.now() - ms;
  const fleet = [
    fleetAgent("session_supervisor", { kind: "idle", since_ms: ago(98 * 60_000) }),
    fleetAgent("session_resident_flake", { kind: "idle", since_ms: ago(95 * 60_000) }),
    fleetAgent("session_resident_rsi", { kind: "unreachable", since_ms: ago(3_600_000) }),
    fleetAgent("session_worker_tests_599", { kind: "working", since_ms: ago(60_000) }),
    fleetAgent("session_worker_docs_590", { kind: "ended", at_ms: ago(86_400_000), end: { how: "stopped" } }),
    fleetAgent("session_worker_old_12", { kind: "ended", at_ms: null, end: { how: "never_started" } }),
  ];
  // GCP's `/api/agents`: no terminal on this host, with or without `?all=true`.
  const host = terminalHost([]);
  const opened: string[] = [];
  const view = await mountConsole(host, null, {
    fleet: { agents: fleet, error: null, checkedAt: Date.now() },
    onOpenAgent: (session) => opened.push(session),
  });
  const rows = () =>
    view.container
      .find("the agents list", (element) => element.nodeName === "SECTION" && element.getAttribute("aria-label") === "智能体")
      .findAll((element) => element.nodeName === "BUTTON" && element.parentNode?.nodeName === "LI");
  const listed = () =>
    rows().map(
      (row) =>
        row
          .find("the agent's id", (element) => element.getAttribute("title")?.startsWith("agent_") === true)
          .getAttribute("title"),
    );

  assert.deepEqual(listed(), [
    "agent_supervisor",
    "agent_resident_flake",
    "agent_resident_rsi",
    "agent_worker_tests_599",
  ]);
  // Each in the server's words without boilerplate idle filler on the card:
  // idle omits "它这一轮已结束，没有待办"/"给它安排工作" from card text (kept
  // in its tooltip), while unreachable and working keep actionable lines.
  const words = rows().map((row) => row.textContent);
  assert.match(words[0], /^supervisor空闲/);
  assert.doesNotMatch(words[0], /它这一轮已结束|给它安排工作/);
  assert.match(rows()[0].getAttribute("title") ?? "", /它这一轮已结束，没有待办 · 给它安排工作/);
  assert.match(words[2], /离线近 2 分钟没有 Bridge 确认它的引擎在运行/);
  assert.match(words[3], /工作中/);
  assert.ok(words.every((text) => !/等待/.test(text)), words.join(" | "));
  assert.ok(words.every((text) => !/没有它的终端/.test(text)), "no row repeats the host's terminals");
  assert.match(view.container.textContent, /另有 2 个已退出的智能体/);
  assert.match(view.container.textContent, /这台主机上没有终端/);

  await view.click(view.button("含已退出"));
  assert.deepEqual(listed(), fleet.map((agent) => agent.agent_id));
  assert.match(rows()[4].textContent, /离线它被停止了/);
  assert.match(rows()[5].textContent, /离线它从未启动/);
  const labels = new Set(rows().map((row) => /^(supervisor|resident flake|resident rsi|worker tests 599|worker docs 590|worker old 12)(工作中|空闲|等你处理|离线)/.exec(row.textContent)?.[1]));
  assert.ok(!labels.has(undefined), [...labels].join(", "));
  assert.doesNotMatch(view.container.textContent, /另有 \d+ 个已退出的智能体/);

  // An agent with no terminal here opens its Fleet page.
  await view.click(rows()[0]);
  assert.deepEqual(opened, ["session_supervisor"]);
  await view.unmount();
});

test("#748 remote resident and temp worker read as live threads with node and task", async () => {
  const ago = (ms: number) => Date.now() - ms;
  const resident = fleetAgent("session_resident_langlogic", { kind: "working", since_ms: ago(120_000) });
  resident.agent_id = "agent_resident_langlogic";
  resident.task_title = "Ship live agent visibility";
  resident.remote = {
    job_id: "agent-2f6164753acc-4b00wgps",
    state: "leased",
    node: "n252",
    node_id: null,
    engine: "claude",
    model: "claude-opus-5-5",
    mission_id: 5,
    task_id: 97,
    mission_name: "Langlogic",
    task_title: "Ship live agent visibility",
    task_state: "delivered",
    task_kind: "resident",
    resident_name: "langlogic",
    leased_at_ms: ago(120_000),
    enqueued_at_ms: ago(180_000),
    lease_expires_ms: null,
    queue_deadline_ms: null,
    since_ms: ago(120_000),
  };
  const worker = fleetAgent("agent_worker_green_95", { kind: "queued", since_ms: ago(30_000) });
  worker.agent_id = "agent_worker_main_green_reflink_95";
  worker.remote = {
    job_id: "agent-748-worker-02",
    state: "queued",
    node: null,
    node_id: null,
    engine: "claude",
    model: "claude-opus-5-5",
    mission_id: 1,
    task_id: 95,
    mission_name: "Green reflink",
    task_title: "Green reflink worker",
    task_state: "assigned",
    task_kind: "ephemeral",
    resident_name: null,
    leased_at_ms: null,
    enqueued_at_ms: ago(30_000),
    lease_expires_ms: null,
    queue_deadline_ms: null,
    since_ms: ago(30_000),
  };
  const host = terminalHost([]);
  const opened: string[] = [];
  const view = await mountConsole(host, null, {
    fleet: { agents: [resident, worker], error: null, checkedAt: Date.now() },
    onOpenAgent: (session) => opened.push(session),
  });
  const text = view.container.textContent ?? "";
  assert.match(text, /常驻 · langlogic/);
  assert.match(text, /临时工作线程/);
  assert.match(text, /n252/);
  assert.match(text, /claude\/claude-opus-5-5/);
  assert.match(text, /Ship live agent visibility/);
  assert.match(text, /Green reflink worker/);
  assert.match(text, /排队中/);
  assert.doesNotMatch(text, /从未启动/);
  // The queued temp worker has no local terminal: clicking opens its detail.
  const rows = view.container
    .find("the agents list", (element) => element.nodeName === "SECTION" && element.getAttribute("aria-label") === "智能体")
    .findAll((element) => element.nodeName === "BUTTON" && element.parentNode?.nodeName === "LI");
  await view.click(rows[1]);
  assert.deepEqual(opened, ["agent_worker_green_95"]);
  await view.unmount();
});

test("a failed discovery reads as a failure with its reason and age, never as a host with no terminals", async () => {
  // PR #353 review: a discovery answered 503 rendered "No terminals on this host".
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const host = terminalHost([]);
  host.discoveryFails = 503;
  const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  const text = view.container.textContent;
  assert.match(text, /这台主机的终端服务没有响应 · 还没有读到过/);
  assert.doesNotMatch(text, /没有终端|没有它的终端/, "no empty host, on no row either");
  assert.match(text, /打开左侧智能体的详情/, "the pane points to the agents' details");
  assert.doesNotMatch(text, /connection refused/, "never the server's words");
  await view.unmount();
});

test("a failed fleet read says so and how old the list is, never 'reading' forever", async () => {
  const host = terminalHost([]);
  const never = await mountConsole(host, null, {
    fleet: { agents: null, error: "HTTP 500: relation spawn_x does not exist", checkedAt: null },
  });
  assert.match(never.container.textContent, /读不到服务器上的智能体记录 · 还没有读到过/);
  assert.doesNotMatch(never.container.textContent, /正在读取智能体/);
  assert.doesNotMatch(never.container.textContent, /relation spawn_x/);
  await never.unmount();

  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const stale = await mountConsole(terminalHost([]), null, {
    fleet: { agents: fleet, error: "HTTP 502", checkedAt: Date.now() - 5 * 60_000 },
  });
  assert.match(stale.container.textContent, /读不到服务器上的智能体记录 · 下面是 .+ 读到的/);
  assert.match(stale.container.textContent, /supervisor/, "the last list stays, marked old");
  await stale.unmount();
});

test("with 含已退出 on, a session's earlier terminal is listed beside the one its row opens", async () => {
  // PR #353 review: an exited terminal and its live successor of one
  // session; both addresses were dropped from the terminal list.
  const fleet = [fleetAgent("session_worker_docs_590", { kind: "working", since_ms: Date.now() - 60_000 })];
  const host = terminalHost([]);
  const owned = (address: string, live: boolean) => ({
    ...discoveredTerminal(address),
    origin: { kind: "spawn_managed", owner_session: "session_worker_docs_590", terminal_name: `spawn-${address}`, workspace: "/repo" },
    state: live ? { state: "live", pid: 4242 } : { state: "exited", cause: { kind: "code", code: 0 } },
  });
  host.listed = [owned("earlier-t1", false), owned("current-t9", true)];
  const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  await view.click(view.button("含已退出"));
  const terminals = view.container.find(
    "the terminal list",
    (element) => element.nodeName === "UL" && /earlier-t1/.test(element.textContent),
  );
  assert.match(terminals.textContent, /earlier-t1/);
  assert.doesNotMatch(terminals.textContent, /current-t9/, "the live one is the row's");
  await view.unmount();
});

test("a refused discovery (401, 403) reads as a failure in plain words, never the server's", async () => {
  // PR #353 review round 2: a rendered 403 showed the server's raw text.
  for (const status of [401, 403]) {
    const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
    const host = terminalHost([]);
    host.discoveryFails = status;
    const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
    const text = view.container.textContent;
    assert.match(text, /无权查看这台主机的终端 · 还没有读到过/, `${status}`);
    assert.doesNotMatch(text, /herdr-core|connection refused|unauthorized|forbidden/i, `${status}: never the server's words`);
    assert.doesNotMatch(text, /没有终端|没有它的终端/, `${status}: no empty host`);
    await view.unmount();
  }
});

test("the Agents header counts nothing: no badge mixing the log's agents with this host's terminals", async () => {
  // PR #353 review round 2: one number of two different lists.
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const view = await mountConsole(terminalHost(["t1", "t2"]), null, {
    fleet: { agents: fleet, error: null, checkedAt: Date.now() },
  });
  const header = view.container.find("the page title", (element) => element.nodeName === "H1");
  assert.equal(header.textContent, "Agents");
  assert.doesNotMatch(header.parentNode?.textContent ?? "", /\d/, "no count beside the title");
  await view.unmount();
});

test("an empty host says so once; the pane points to the agents' details and their input", async () => {
  // PR #353 round 3 review: "No terminals on this host" twice, and a hint
  // that input needs the worker's host.
  const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
  const view = await mountConsole(terminalHost([]), null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
  const text = view.container.textContent;
  assert.equal(text.split("这台主机上没有终端").length - 1, 1, text);
  assert.match(text, /打开左侧智能体的详情/);
  assert.match(text, /在它的详情里可以给它发消息/);
  assert.doesNotMatch(text, /输入只在|input .*only/);
  await view.unmount();
});

test("a refused read again after a successful one says when the list was last read, and hides it", async () => {
  // PR #353 round 3 review: a 403 after a read said "never read yet".
  for (const status of [401, 403]) {
    const fleet = [fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 60_000 })];
    const host = terminalHost(["t1"]);
    const view = await mountConsole(host, null, { fleet: { agents: fleet, error: null, checkedAt: Date.now() } });
    const rowsOfT1 = () =>
      view.container.findAll((element) => element.nodeName === "LI" && /t1/.test(element.textContent)).length;
    assert.ok(rowsOfT1() > 0, `${status}: read`);
    host.discoveryFails = status;
    await view.click(view.button(REFRESH));
    const text = view.container.textContent;
    assert.match(text, /无权查看这台主机的终端 · 上次读到是/, `${status}: ${text}`);
    assert.doesNotMatch(text, /还没有读到过/, `${status}`);
    assert.equal(rowsOfT1(), 0, `${status}: the refused list is hidden`);
    await view.unmount();
  }
});

// ---------------------------------------------------------------------------
// R2 (Codex round 1 on PR #454): choice chord resolution + click-time guard
// pin, the restored default policy table, the queue-intent screen-check lock,
// IME / key-repeat / disabled-Enter hardening, and the small P2s (floor-down
// font fit, roving radios, KeysDrawer manual-override lifecycle).
// ---------------------------------------------------------------------------

test("R2 pure: fitScreenFontSize rounds the half step DOWN before clamping", () => {
  // 618 / (100 * 0.6) = 10.3 -> floor half-step 10 (round-to-nearest would give 10.5).
  assert.equal(consoleHelpers.fitScreenFontSize(618, 100, 0.6), 10);
  // 627 / 60 = 10.45 -> floor half-step 10 (nearest would step to 10.5).
  assert.equal(consoleHelpers.fitScreenFontSize(627, 100, 0.6), 10);
  // Exactly 10.5 stays 10.5.
  assert.equal(consoleHelpers.fitScreenFontSize(630, 100, 0.6), 10.5);
  // Default 0.6 ratio: 720 / (120 * 0.6) = 10.
  assert.equal(consoleHelpers.fitScreenFontSize(720, 120), 10);
  assert.equal(consoleHelpers.fitScreenFontSize(2000, 80), 12, "clamp to the native max");
  assert.equal(consoleHelpers.fitScreenFontSize(100, 200), 9.5, "clamp to the readable floor");
  assert.equal(consoleHelpers.fitScreenFontSize(Number.NaN, 80), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(0, 80), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(100, 0), 12);
  assert.equal(consoleHelpers.fitScreenFontSize(100, 1.5), 12, "cols must be an integer");
  assert.equal(consoleHelpers.fitScreenFontSize(100, 80, 0), 9.5, "a zero ratio falls back to 0.6; the tiny ideal then clamps to the readable floor");
});

test("UX simplification: mode/width toggles, intent radiogroup, guard switch, Direct-Kbd and KeysDrawer are absent", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const text = view.container.textContent;

  for (const removed of [
    "屏幕宽度模式",
    "发送方式",
    "终端按键 / 接管",
    "仅画面未变时送达",
    "直接键盘已关闭",
    "直接键盘开启",
    "原生交互",
    "切到快照",
  ]) {
    assert.ok(!text.includes(removed), `rendered HTML omits removed label: ${removed}`);
  }
  assert.equal(view.container.findAll((el) => el.getAttribute("data-observe-mode") !== null).length, 0);
  assert.equal(view.container.findAll((el) => el.hasAttribute("data-direct-kbd-toggle")).length, 0);
  assert.equal(view.container.findAll((el) => el.getAttribute("data-radio-value") === "one-to-one").length, 0);
  assert.doesNotMatch(text, /guard 0x/, "raw guard hash is omitted from screen chrome");
  await view.unmount();
});

test("UX simplification: auto-routes queue on exited terminal and auto on idle/working terminal with state-aware placeholders", async () => {
  let state: "idle" | "working" | "exited" = "idle";
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => {
    const base = snapshotOf(address, turn);
    if (state === "exited") {
      return {
        ...base,
        live_state: { state: "exited", cause: { kind: "code", code: 0 } },
      };
    }
    return { ...base, agent_status: state };
  };
  const view = await mountConsole(host, "t1");

  // Idle -> placeholder reflects immediate send, dispatches with mode: "auto".
  assert.match(draftField(view).getAttribute("placeholder") ?? "", /Enter 立即发送/);
  await view.type(draftField(view), "idle prompt");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(Object.prototype.hasOwnProperty.call(host.deliveries[0].body, "expected_guard"), false);

  // Working -> placeholder explains auto queue/deliver & interrupt, dispatches with mode: "auto".
  state = "working";
  await view.click(view.button(REFRESH));
  assert.match(draftField(view).getAttribute("placeholder") ?? "", /代理运行中：Enter 排队适时送达，Ctrl\/⌘\+Enter 立即插话/);
  await view.type(draftField(view), "working prompt");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].body.mode, "auto");

  // Exited -> placeholder explains queue until resumed, dispatches with mode: "queue" & no expected_guard.
  state = "exited";
  await view.click(view.button(REFRESH));
  assert.match(draftField(view).getAttribute("placeholder") ?? "", /终端已退出：发送的消息将先排队/);
  await view.type(draftField(view), "exited prompt");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 3);
  assert.equal(host.deliveries[2].body.mode, "queue");
  assert.equal(Object.prototype.hasOwnProperty.call(host.deliveries[2].body, "expected_guard"), false);
  await view.unmount();
});

test("#617 composer ergonomics: Ctrl+Enter steers a busy agent, big pastes fold into chips, Ctrl+S stashes", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({ ...snapshotOf(address, turn), agent_status: "working" });
  const view = await mountConsole(host, "t1");
  const draft = draftField(view);

  // Busy: Ctrl+Enter is the opposite action and steers.
  await view.type(draft, "steer now");
  const steer = fire(draft, "keydown", { key: "Enter", ctrlKey: true });
  await settle();
  assert.equal(steer.defaultPrevented, true);
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].body.mode, "steer");

  // A 32 KiB paste folds into a chip and leaves after the typed text.
  const big = "y".repeat(32_768);
  await view.type(draft, "look:");
  const paste = fire(draft, "paste", { clipboardData: { getData: () => big } });
  await settle();
  assert.equal(paste.defaultPrevented, true);
  const chips = () => view.container.findAll((el) => el.hasAttribute("data-folded-paste"));
  assert.equal(chips().length, 1);
  assert.equal(draft.value, "look:");
  // Ctrl+S stashes the whole draft (chip included) and empties the composer.
  const push = fire(draft, "keydown", { key: "s", ctrlKey: true });
  await settle();
  assert.equal(push.defaultPrevented, true);
  assert.equal(draft.value, "");
  assert.equal(chips().length, 0);
  // Ctrl+S on the empty draft restores it, chip and all.
  fire(draft, "keydown", { key: "s", ctrlKey: true });
  await settle();
  assert.equal(draft.value, "look:");
  assert.equal(chips().length, 1);
  // The send byte limit still counts the folded text: nothing leaves.
  fire(draft, "keydown", { key: "Enter" });
  await settle();
  assert.equal(host.deliveries.length, 1);
  assert.equal(sendButton(view).hasAttribute("disabled"), true);
  // Removing the chip leaves the typed text to send on the default route.
  await view.click(view.container.findAll((el) => el.hasAttribute("data-folded-paste-remove"))[0]);
  assert.equal(chips().length, 0);
  fire(draft, "keydown", { key: "Enter" });
  await settle();
  assert.equal(host.deliveries.length, 2);
  assert.equal(host.deliveries[1].body.mode, "auto");
  assert.equal(host.deliveries[1].body.text, "look:");
  await view.unmount();
});

test("UX simplification: unified Send/Stop button switches cleanly between Send and single-click Interrupt", async () => {
  let agentStatus: "idle" | "working" = "idle";
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...snapshotOf(address, turn),
    agent_status: agentStatus,
  });
  const view = await mountConsole(host, "t1");

  // Idle: only disabled Send button, zero Stop buttons.
  assert.equal(stopButtons(view).length, 0, "idle shows no Stop button");
  assert.equal(sendButton(view).hasAttribute("disabled"), true);

  // Working + empty draft: primary action becomes single-click Interrupt ("中断").
  agentStatus = "working";
  await view.click(view.button(REFRESH));
  assert.equal(
    view.container.findAll((el) => el.hasAttribute("data-composer-send")).length,
    0,
    "working + empty draft replaces Send with Stop",
  );
  const primaryStop = stopButton(view);
  assert.equal(primaryStop.textContent.trim(), INTERRUPT);
  assert.equal(primaryStop.hasAttribute("disabled"), false);

  // Typing text in working state shows Send + compact square Stop icon button side-by-side.
  await view.type(draftField(view), "follow up");
  assert.equal(sendButton(view).textContent.trim(), SEND_BUTTON);
  assert.equal(sendButton(view).hasAttribute("disabled"), false);
  const compactStop = stopButton(view);
  assert.equal(compactStop.getAttribute("aria-label"), "中断当前执行");

  // Single click on Stop fires interrupt immediately without two-click confirmation ("再点一次").
  await view.click(compactStop);
  assert.ok(!view.container.textContent.includes("再点一次确认中断"), "no two-click confirm prompt");
  assert.deepEqual(interrupts(host), [
    { address: "t1", action: { action: "interrupt", timeout_ms: 5_000 }, status: 200 },
  ]);

  // Clear draft back to working + empty -> primary Stop fires single-click interrupt again.
  await view.type(draftField(view), "");
  await view.click(stopButton(view));
  assert.equal(interrupts(host).length, 2, "primary Stop interrupts on first click");
  await view.unmount();
});

test("UX simplification: ByteCount hides below 75% threshold and appears at >= 75% or over limit", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const byteBadges = () => view.container.findAll((el) => el.hasAttribute("data-byte-count"));

  await view.type(draftField(view), "short draft");
  assert.equal(byteBadges().length, 0, "short draft hides ByteCount");

  const thresholdDraft = "a".repeat(6_144);
  await view.type(draftField(view), thresholdDraft);
  assert.equal(byteBadges().length, 1, "75% of 8192B reveals ByteCount");
  assert.match(byteBadges()[0].textContent, /^6144\/8192 B$/);
  assert.equal(sendButton(view).hasAttribute("disabled"), false);

  await view.type(draftField(view), "a".repeat(8_193));
  assert.equal(byteBadges().length, 1);
  assert.match(byteBadges()[0].textContent, /^8193\/8192 B$/);
  assert.equal(sendButton(view).hasAttribute("disabled"), true, "over limit disables Send");
  await view.unmount();
});

test("R2 rendered: a footer-numbered choice clicks as the digit plus Enter, guarded against the click screen", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => footerMenuSnapshot(address, turn, 3);
  const view = await mountConsole(host, "t1");

  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "the footer grammar makes Option 2 clickable");
  assert.equal(option2.getAttribute("data-choice-index"), "2");
  await view.click(option2);

  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "Case A: the footer range turns the clicked number into [digit, Enter] on the G0 guard",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R3 rendered: a clean line-ordered 1..=3 arrow menu walks Gamma two Down steps from the anchor", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => arrowMenuSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  const alpha = choiceButton(view, "Alpha");
  assert.equal(alpha.hasAttribute("disabled"), false, "the selected anchor is clickable (delta 0 -> Enter)");
  const gamma = choiceButton(view, "Gamma");
  assert.equal(gamma.hasAttribute("disabled"), false, "Gamma is reachable by the contiguous arrow walk");
  assert.equal(gamma.getAttribute("data-choice-index"), "3");
  await view.click(gamma);
  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["down", "down", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "Case B: Gamma is two Down steps from the selected Alpha anchor, then Enter",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R2 rendered: a choice queued behind a held reload that moves the menu guard is pinned and refused with no POST", async () => {
  const host = terminalHost(["t1"]);
  // Turn 0 (the screen on show at click time) is the footer menu G0; once the
  // earlier Option 1 action moved the turn to 1, the released reload is the
  // cleared idle screen G1 (null -> the default snapshotOf factory).
  host.snapshotFor = (address, turn) => (turn === 0 ? footerMenuSnapshot(address, 0, 3) : null);
  const view = await mountConsole(host, "t1");

  // Link 0: Option 1 POSTs on G0 (turn -> 1) while its post-action reload is held.
  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.heldSnapshots, 1, "Option 1's reload is held");

  // Option 2 is clicked against the still-shown M0 footer; its link queues
  // behind Link 0's held reload.
  await view.click(choiceButton(view, "Option 2"));
  assert.equal(host.actions.length, 1, "the choice link waits its turn: no POST yet");
  assert.equal(chords(host, "2", "enter").length, 0);

  // Release the reload: Link 0 lands the idle G1 screen; Link 1 then binds and
  // the click-time G0 pin mismatches -> clean changed-screen refusal, zero POST.
  host.releaseSnapshots();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "the pinned choice is refused, never sent against G1");
  assert.deepEqual(
    host.actions.map((sent) => sent.action),
    [{ action: "send_keys", keys: ["1", "enter"], expected_guard: host.guardAfter(0) }],
  );
  assert.equal(chords(host, "2", "enter").length, 0);
  assert.equal(host.conflicts(), 0);
  assert.match(
    said(view, "alert").join("\n"),
    /点击时的选项画面已变化/,
    "the operator sees the choice-specific changed-screen banner",
  );
  await view.unmount();
});

test("R2 rendered: the draft textarea never sends on IME commit, a key repeat or a disabled send, and Shift+Enter keeps newline", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const draft = draftField(view);

  // Empty draft -> the send is disabled, but Enter is still swallowed first so
  // it cannot insert a newline or bump the draft store.
  const disabledEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(disabledEnter.defaultPrevented, true, "disabled-send Enter is preventDefaulted");
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "hold me");
  const repeatEnter = fire(draft, "keydown", { key: "Enter", repeat: true });
  assert.equal(repeatEnter.defaultPrevented, true, "a held repeat is swallowed before the send gate");
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "hold me", "the repeat did not clear or submit the draft");

  // Shift+Enter is the native newline: the handler leaves it alone.
  const shiftEnter = fire(draft, "keydown", { key: "Enter", shiftKey: true });
  assert.equal(shiftEnter.defaultPrevented, false, "Shift+Enter keeps the textarea newline");
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "");

  // IME composition: the composing Enter (and the commit Enter right after
  // compositionend, inside the 50 ms guard window) belongs to the IME.
  fire(draft, "compositionstart");
  const imeEnter = fire(draft, "keydown", { key: "Enter", isComposing: true });
  assert.equal(imeEnter.defaultPrevented, false, "an IME-composing Enter is not swallowed");
  fire(draft, "compositionend");
  const commitEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(commitEnter.defaultPrevented, false, "the post-composition commit Enter is not sent inside the 50 ms guard window");
  const processKey = fire(draft, "keydown", { key: "Process" });
  assert.equal(processKey.defaultPrevented, false, "key === Process is an IME key");
  const keyCode229 = fire(draft, "keydown", { key: "Enter", keyCode: 229 });
  assert.equal(keyCode229.defaultPrevented, false, "keyCode 229 is an IME key");
  assert.equal(host.deliveries.length, 0);

  // After the composition window expires a plain Enter sends normally.
  await new Promise((resolve) => setTimeout(resolve, 60));
  await view.type(draft, "after ime");
  const plainEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(plainEnter.defaultPrevented, true);
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1, "normal Enter after IME still dispatches");
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(draftField(view).value, "");
  await view.unmount();
});


// ---------------------------------------------------------------------------
// R3 surgical fixes (Codex High CR R2): footer authority over Case B, the
// strict single clean line-ordered menu block, and the exited-terminal
// roving-tab stop.
// ---------------------------------------------------------------------------

test("R3 rendered: a stray transcript `3.` above a live [1-2] footer is disabled with guidance; in-footer digits still send", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => strayFooterSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  const stray = choiceButton(view, "Run diagnostics");
  assert.equal(stray.hasAttribute("disabled"), true, "the out-of-footer stray row fails closed");
  assert.equal(stray.getAttribute("data-choice-index"), "3");
  const strayTitle = stray.getAttribute("title") ?? "";
  assert.match(strayTitle, /无法从当前选中项推算方向键序列/);
  assert.match(strayTitle, /直接在终端内操作/, "the tooltip guides direct terminal interaction");

  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "Option 2 is inside the live [1-2] footer");
  assert.equal(option2.getAttribute("data-choice-index"), "2");
  await view.click(option2);

  assert.deepEqual(
    host.actions.map((sent) => ({ address: sent.address, action: sent.action, status: sent.status })),
    [
      {
        address: "t1",
        action: { action: "send_keys", keys: ["2", "enter"], expected_guard: host.guardAfter(0) },
        status: 200,
      },
    ],
    "the footer is authoritative: Option 2 sends [2, Enter] on G0 and the stray 3 never falls through to a walk",
  );
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("R3 rendered: a mixed unnumbered glyph row makes the whole arrow menu fail closed with guidance and no POST", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => mixedGlyphMenuSnapshot(address, turn);
  const view = await mountConsole(host, "t1");

  for (const label of ["Alpha", "Beta", "Gamma"]) {
    const button = choiceButton(view, label);
    assert.equal(button.hasAttribute("disabled"), true, `${label} is disabled when a glyph-only row is mixed in`);
    assert.match(button.getAttribute("title") ?? "", /无法从当前选中项推算方向键序列/);
  }
  const glyph = choiceButton(view, "glyph-only row");
  assert.equal(glyph.hasAttribute("disabled"), true, "the unnumbered glyph row itself is disabled");
  assert.equal(glyph.getAttribute("data-choice-index"), "");
  assert.match(glyph.getAttribute("title") ?? "", /直接在终端内操作/);
  assert.equal(host.actions.length, 0, "no choice chord is sent for a non-canonical menu");
  assert.equal(host.deliveries.length, 0);
  await view.unmount();
});

test("R3 rendered: on an exited terminal auto-routing picks durable queue mode without expected_guard and omits Stop", async () => {
  const host = terminalHost(["t1"]);
  host.snapshotFor = (address, turn) => ({
    ...snapshotOf(address, turn),
    live_state: { state: "exited", cause: { kind: "code", code: 0 } },
  });
  const view = await mountConsole(host, "t1");

  assert.equal(
    view.container.findAll(
      (el) => el.getAttribute("role") === "radiogroup" && el.getAttribute("aria-label") === "发送方式",
    ).length,
    0,
    "manual intent radiogroup is absent",
  );
  assert.equal(stopButtons(view).length, 0, "exited terminal never shows Stop");

  await view.type(draftField(view), "durable after exit");
  await view.click(sendButton(view));
  await settle();
  await settle();

  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "queue");
  assert.equal(
    Object.prototype.hasOwnProperty.call(host.deliveries[0].body, "expected_guard"),
    false,
    "a plain queue dispatch carries no screen guard even though the exited snapshot has one",
  );
  assert.equal(draftField(view).value, "", "the queue draft is released after dispatch");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

// ===========================================================================
// Independent Seed QA — PR #454 Round 3 acceptance suite (qa454-r3-seed).
// Adversarial rendered probes for the R3 matrix: click-time guard pinning,
// exited keyboard/Queue vs screenCheck, the IME 50 ms boundary, real 2 s
// poll-driven drawer behaviour, and the presentation-only Fit/1:1 contract.
// ===========================================================================

/** Real wall-clock wait (the console's own polls run on unref'd timers). */
function qa454Sleep(ms: number): Promise<void> {
  return new Promise<void>((resolve) => setTimeout(resolve, ms));
}

test("QA454-R3-seed-render-A: a choice pinned across a held guard-moving reload is refused with ZERO choice POST; subsequent work binds the fresh guard", async () => {
  const host = terminalHost(["t1"]);
  // G0 is a live [1-2] footer menu at click time; turn >= 1 clears to idle (G1).
  host.snapshotFor = (address, turn) =>
    turn === 0 ? footerMenuSnapshot(address, 0, 2) : null;
  const view = await mountConsole(host, "t1");

  // Link 0: Option 1 POSTs on G0 (turn -> 1) while its post-action reload is held.
  host.holdingSnapshots = true;
  await view.click(choiceButton(view, "Option 1"));
  assert.equal(host.actions.length, 1);
  assert.equal(host.actions[0].action.action, "send_keys");
  assert.equal(host.actions[0].action.expected_guard, host.guardAfter(0));
  assert.equal(host.heldSnapshots, 1);

  // Option 2 is clicked against the still-shown G0 footer; its serialized link
  // queues behind Link 0's held reload.
  const option2 = choiceButton(view, "Option 2");
  assert.equal(option2.hasAttribute("disabled"), false, "the G0 footer choice is clickable");
  await view.click(option2);
  assert.equal(host.actions.length, 1, "the pinned choice waits its chain turn");
  assert.equal(chords(host, "2", "enter").length, 0, "the [2, Enter] chord has not POSTed");

  // Release: Link 0 lands the G1 idle screen; Option 2 re-binds to G1 while its
  // click pin is G0 -> client-side refusal, zero extra POST.
  host.releaseSnapshots();
  await settle();
  await settle();
  await settle();
  assert.equal(host.actions.length, 1, "only Link 0 ever reached the host");
  assert.equal(chords(host, "2", "enter").length, 0, "the pinned choice never sends its chord");
  assert.equal(host.conflicts(), 0, "the mismatch is refused client-side, not a 409");
  assert.match(
    said(view, "alert").join("\n"),
    /点击时的选项画面已变化/,
    "the choice-specific changed-screen banner is shown",
  );
  assert.equal(boundGuard(view), host.guardAfter(1), "the fresh G1 guard is bound cleanly");

  await view.type(draftField(view), "follow up on fresh screen");
  await view.click(sendButton(view));
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});




test("QA454-R3-seed-render-D: the IME commit window is a strict 50ms boundary; Process/229/repeat/disabled Enter are swallowed; Shift+Enter is free; the preserved draft sends after the window", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");
  const draft = draftField(view);

  // Empty draft -> send disabled, but plain Enter is preventDefaulted first so
  // it cannot insert a newline or bump the draft store.
  const emptyEnter = fire(draft, "keydown", { key: "Enter" });
  assert.equal(emptyEnter.defaultPrevented, true);
  assert.equal(host.deliveries.length, 0);

  await view.type(draft, "qa ime boundary");

  // A held repeat with text is swallowed before the send gate; draft preserved.
  const repeatEnter = fire(draft, "keydown", { key: "Enter", repeat: true });
  assert.equal(repeatEnter.defaultPrevented, true);
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "qa ime boundary");

  // Shift+Enter is the native newline: the handler leaves it untouched.
  const shiftEnter = fire(draft, "keydown", { key: "Enter", shiftKey: true });
  assert.equal(shiftEnter.defaultPrevented, false);
  assert.equal(host.deliveries.length, 0);

  // WebKit/IME key signals are never treated as send.
  fire(draft, "compositionstart");
  const composingEnter = fire(draft, "keydown", { key: "Enter", isComposing: true });
  assert.equal(composingEnter.defaultPrevented, false);
  fire(draft, "compositionend");
  const processKey = fire(draft, "keydown", { key: "Process" });
  assert.equal(processKey.defaultPrevented, false);
  const keyCode229 = fire(draft, "keydown", { key: "Enter", keyCode: 229 });
  assert.equal(keyCode229.defaultPrevented, false);

  // ~20 ms after compositionend: inside the 50 ms guard window the confirming
  // Enter belongs to the IME — not prevented, no send, draft untouched.
  await qa454Sleep(20);
  const insideWindow = fire(draft, "keydown", { key: "Enter" });
  assert.equal(insideWindow.defaultPrevented, false, "Enter inside the 50ms post-composition window is suppressed");
  assert.equal(host.deliveries.length, 0);
  assert.equal(draft.value, "qa ime boundary");

  // ~65+ ms after compositionend: outside the window the plain Enter is ours:
  // preventDefault and submit the preserved draft.
  await qa454Sleep(45);
  const outsideWindow = fire(draft, "keydown", { key: "Enter" });
  assert.equal(outsideWindow.defaultPrevented, true, "Enter past the 50ms window submits");
  await settle();
  await settle();
  assert.equal(host.deliveries.length, 1);
  assert.equal(host.deliveries[0].status, 200);
  assert.equal(host.deliveries[0].body.mode, "auto");
  assert.equal(host.deliveries[0].body.text, "qa ime boundary");
  assert.equal(draftField(view).value, "", "the preserved draft is released after the boundary send");
  assert.equal(host.conflicts(), 0);
  await view.unmount();
});

test("QA454-R3-seed-render-E: REAL 2s snapshot polls automatically show and clear choice buttons on prompt transitions", async () => {
  const host = terminalHost(["t1"]);
  let menuMode: "menu" | "idle" = "menu";
  host.snapshotFor = (address, turn) =>
    menuMode === "menu" ? footerMenuSnapshot(address, turn, 2) : null;
  const view = await mountConsole(host, "t1");
  const choiceEls = () => view.container.findAll((el) => el.hasAttribute("data-choice-index"));
  const snapshotReads = () =>
    host.timeline.filter((entry) => entry === "snapshot of t1 read").length;

  assert.equal(choiceEls().length, 2, "the blocked menu renders choices on initial load");
  const readsAtStart = snapshotReads();

  // Poll lands cleared idle screen: choices disappear automatically.
  menuMode = "idle";
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsAtStart, "a 2s interval poll re-read the snapshot");
  assert.equal(choiceEls().length, 0, "choices clear when prompt clears");

  // Menu returns via poll: choices reappear automatically without any toggle.
  menuMode = "menu";
  const readsBeforeMenu = snapshotReads();
  await qa454Sleep(2400);
  await settle();
  assert.ok(snapshotReads() > readsBeforeMenu, "the returning menu arrived via a poll");
  assert.equal(choiceEls().length, 2, "choices appear when prompt returns");
  assert.equal(host.actions.length, 0);
  assert.equal(host.deliveries.length, 0);
  await view.unmount();
});

test("QA454-R3-seed-render-F: auto-fit width has no Fit/1:1 radiogroup, preserves half-floor font contract and emits zero wire mutations", async () => {
  const host = terminalHost(["t1"]);
  const view = await mountConsole(host, "t1");

  assert.equal(
    view.container.findAll(
      (el) => el.getAttribute("role") === "radiogroup" && el.getAttribute("aria-label") === "屏幕宽度模式",
    ).length,
    0,
    "Fit/1:1 radiogroup is removed",
  );
  assert.equal(host.actions.length, 0);
  assert.equal(host.deliveries.length, 0);

  // The pure Fit contract: largest HALF-PIXEL-FLOORED size in [9.5, 12].
  const fitFont = consoleHelpers.fitScreenFontSize;
  assert.equal(fitFont(720, 120, 0.6), 10, "exact 10px band");
  assert.equal(fitFont(760, 120, 0.6), 10.5, "ideal 10.555 floors to the 10.5 half step");
  assert.equal(fitFont(700, 200, 0.6), 9.5, "an over-wide 200-col line clamps to the 9.5px floor (scroll fallback)");
  assert.equal(fitFont(1440, 80, 0.6), 12, "a narrow column count clamps to the 12px native ceiling");
  assert.equal(fitFont(Number.NaN, 80), 12, "an invalid measurement falls back to 12px");
  assert.equal(fitFont(800, 0), 12, "an invalid column count falls back to 12px");

  // Source contract: Fit is hardwired directly without setWidthMode or PTY resize.
  const panelSource = readFileSync(
    new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.ok(!panelSource.includes("setWidthMode"), "AgentScreenPanel omits width-mode toggle state");
  assert.match(
    panelSource,
    /className="whitespace-pre font-\[inherit\]"\s+style=\{\{ fontSize: fitFontSize \}\}/,
    "the scaled font is applied as presentation inline style on the pre",
  );
  assert.ok(
    !/SIGWINCH|sigwinch|resizePty|ptyResize|resizeTerminal|resize_terminal|postTerminalResize/.test(panelSource),
    "the screen panel emits no PTY resize / SIGWINCH",
  );
  assert.ok(
    !/agentActionUrl|postAgentAction|postGlobalAgentAction/.test(panelSource),
    "the screen panel never posts an agent action",
  );
  await view.unmount();
});

test("toolbar polish: conditional Retry, snapshot-only age, unified split pill, responsive summary strip & active agent count", async () => {
  const active = fleetAgent("session_supervisor", { kind: "idle", since_ms: Date.now() - 30_000 });
  const exited = Array.from({ length: 8 }, (_, idx) =>
    fleetAgent(`session_worker_${idx + 1}`, {
      kind: "ended",
      at_ms: Date.now() - (idx + 1) * 60_000,
      end: { how: "stopped" },
    }),
  );
  const fleetRead = { agents: [active, ...exited], error: null, checkedAt: Date.now() };

  // 1. Mobile list view (no terminal selected): summary strip is visible and
  //    counts only the 1 active agent matching the sidebar while includeAll=false.
  const listHost = terminalHost(["t1"]);
  const listView = await mountConsole(listHost, null, { fleet: fleetRead });
  const listStrip = listView.container.find(
    "summary strip on list view",
    (el) => el.getAttribute("data-testid") === "agents-summary-strip",
  );
  assert.doesNotMatch(listStrip.getAttribute("class") ?? "", /\bhidden\b/, "list view shows summary strip");
  assert.ok(listStrip.textContent.includes("智能体 1"), `strip counts 1 active agent: ${listStrip.textContent}`);
  assert.ok(listView.container.textContent.includes("智能体 (1)"), "sidebar also shows 1 active agent");
  assert.ok(listView.container.textContent.includes("另有 8 个已退出的智能体"), "sidebar notes 8 exited agents");

  // Toggling Include exited updates both strip and sidebar to 9.
  await listView.click(listView.button("含已退出"));
  assert.ok(listStrip.textContent.includes("智能体 9"), `strip updates to 9 with includeAll: ${listStrip.textContent}`);
  assert.ok(listView.container.textContent.includes("智能体 (9)"), "sidebar updates to (9) with includeAll");
  await listView.unmount();

  // 2. Detail view (terminal selected): summary strip & Include exited hide on
  //    < md mobile detail, back bar omits duplicate address, snapshot mode shows
  //    age & unified split pill without Retry, and fallback live mode reveals Retry.
  const detailHost = terminalHost(["t1"]);
  const detailView = await mountConsole(detailHost, "t1", { fleet: fleetRead, liveTerminal: "connecting" });
  const detailStrip = detailView.container.find(
    "summary strip on detail view",
    (el) => el.getAttribute("data-testid") === "agents-summary-strip",
  );
  assert.match(detailStrip.getAttribute("class") ?? "", /\bhidden md:flex\b/, "summary strip hides on < md detail view");
  const includeExitedBtn = detailView.button("含已退出");
  assert.match(includeExitedBtn.getAttribute("class") ?? "", /\bmax-md:hidden\b/, "Include exited hides on < md detail view");

  const mobileBack = detailView.container.find(
    "mobile back button",
    (el) => el.hasAttribute("data-mobile-back"),
  );
  assert.equal(
    mobileBack.parentNode?.textContent.trim(),
    "终端列表",
    "mobile back bar does not repeat selectedAddress above the identity card",
  );

  // Unified split pill contains both standalone and new-tab anchors.
  const splitPill = detailView.container.find(
    "unified standalone split pill",
    (el) => el.hasAttribute("data-standalone-split"),
  );
  const standaloneAnchor = splitPill.find(
    "standalone anchor inside split pill",
    (el) => el.nodeName === "A" && el.hasAttribute("data-open-standalone-terminal"),
  );
  const newTabAnchor = splitPill.find(
    "new-tab anchor inside split pill",
    (el) => el.nodeName === "A" && el.hasAttribute("data-open-terminal-tab"),
  );
  assert.ok(standaloneAnchor && newTabAnchor, "both anchors live inside the split pill");
  assert.equal(standaloneAnchor.getAttribute("href"), newTabAnchor.getAttribute("href"));
  assert.equal(newTabAnchor.getAttribute("target"), "_blank");
  const attachNotice = detailView.container.find(
    "connecting notice",
    (el) => el.getAttribute("data-attach-notice") === "connecting",
  );
  assert.equal(attachNotice.findAll((el) => el.nodeName === "A").length, 0);


  // Always-live auto-attach in Node 22+ (typeof WebSocket === "function"):
  // stays in connecting in MiniDom (no ResizeObserver), omits removed mode
  // toggles, suppresses snapshot age, and omits Retry while connecting/live.
  assert.equal(
    detailView.container.findAll((el) => el.getAttribute("data-observe-mode") !== null).length,
    0,
    "Live/Snapshot mode toggle is removed",
  );
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-snapshot-age")).length,
    0,
    "connecting/live mode suppresses snapshot age",
  );
  assert.equal(
    detailView.container.findAll((el) => el.hasAttribute("data-attach-retry")).length,
    0,
    "connecting live state omits conditional Retry",
  );

  const panelSource = readFileSync(
    new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url),
    "utf8",
  );
  assert.match(
    panelSource,
    /xtermGateOpen && effectiveAttach\.kind === "fallback" && effectiveAttach\.canRetry && \(/,
    "Retry renders strictly on retryable fallback",
  );
  assert.match(
    panelSource,
    /\(!xtermGateOpen \|\| effectiveAttach\.kind === "fallback"\) &&\s*scopedSnapshotState\.kind === "ready" && \(/,
    "snapshot age renders strictly when exited, activity-mode, or in fallback",
  );
  assert.match(
    panelSource,
    /\(effectiveAttach\.kind === "fallback" \|\| effectiveAttach\.kind === "reconnecting"\) &&\s*effectiveAttach\.canRetry && \(/,
    "notice strip offers manual Retry during both fallback and reconnecting",
  );
  await detailView.unmount();
});

test("Agents sidebar declutters multi-host terminals: omits 外部/未知/80×24 spam and deduplicates names", async () => {
  const ago = (ms: number) => Date.now() - ms;
  const fleet = [
    fleetAgent("session_supervisor", { kind: "idle", since_ms: ago(29 * 60_000) }),
    fleetAgent("session_resident_ops", { kind: "idle", since_ms: ago(17 * 60_000) }),
    fleetAgent("session_worker_obj_599", { kind: "idle", since_ms: ago(16 * 3_600_000) }),
  ];
  const host = terminalHost([]);
  const makeManaged = (address: string, owner: string) => ({
    ...discoveredTerminal(address),
    name: address,
    cwd: "/home/ckl",
    origin: {
      kind: "spawn_managed" as const,
      owner_session: owner,
      terminal_name: address,
      workspace: "/home/ckl",
    },
  });
  const makeExt = (
    address: string,
    name: string,
    agent: string | null,
    cwd: string,
    observeOnly: boolean,
  ) => ({
    ...discoveredTerminal(address),
    name,
    title: name,
    agent,
    cwd,
    origin: { kind: "external" as const },
    agent_status: "unknown" as const,
    labels: observeOnly ? { "spawn.control": "observe_only" } : {},
  });

  host.listed = [
    makeManaged("orb/t31", "session_supervisor"),
    makeManaged("orb/t38", "session_resident_ops"),
    makeManaged("orb/t34", "session_worker_obj_599"),
    makeExt("n199/t0", "n199-016-196", "claude", "/home/tiger", false),
    makeExt("orb/tmux-0", "spawn", null, "/home/ckl", false),
    makeExt("desktop/proc-101", "codex", "codex", "", true),
    makeExt("desktop/proc-102", "opencode", "opencode", "/tmp", true),
    makeExt("desktop/proc-103", "opencode", "opencode", "/home/ckl", true),
    makeExt("mac24/proc-201", "claude", "claude", "", true),
  ];

  const view = await mountConsole(host, "desktop/proc-103", {
    fleet: { agents: fleet, error: null, checkedAt: Date.now() },
  });

  const agentRows = view.container
    .find("agents section", (el) => el.nodeName === "SECTION" && el.getAttribute("aria-label") === "智能体")
    .findAll((el) => el.nodeName === "BUTTON" && el.parentNode?.nodeName === "LI");
  assert.equal(agentRows.length, 3);
  assert.ok(agentRows[0].textContent.includes("orb · t31"));
  assert.doesNotMatch(agentRows[0].textContent, /orb\/t31/);
  assert.doesNotMatch(agentRows[0].textContent, /可交互|它这一轮已结束|给它安排工作/);

  const otherSection = view.container.find(
    "other terminals list",
    (el) => el.nodeName === "UL" && el.textContent.includes("n199 · /home/tiger"),
  );
  const extRows = otherSection.findAll((el) => el.nodeName === "BUTTON" && el.parentNode?.nodeName === "LI");
  assert.equal(extRows.length, 6);
  const combined = extRows.map((el) => el.textContent).join("\n");
  assert.doesNotMatch(combined, /外部|未知|80×24|n199-016-196/, "noisy pills, raw dimensions, and hostname titles are removed");
  assert.ok(extRows[0].textContent.includes("claude") && extRows[0].textContent.includes("n199 · /home/tiger"));
  assert.ok(extRows[0].textContent.includes("可交互"));
  assert.ok(extRows[1].textContent.includes("spawn") && extRows[1].textContent.includes("orb · /home/ckl"));
  assert.ok(extRows[2].textContent.includes("codex") && extRows[2].textContent.includes("desktop · proc-101"));
  assert.equal(extRows[2].textContent.split("codex").length - 1, 1, "agent/name not duplicated");
  assert.ok(extRows[3].textContent.includes("opencode") && extRows[3].textContent.includes("desktop · /tmp"));
  assert.ok(extRows[4].textContent.includes("opencode") && extRows[4].textContent.includes("desktop · /home/ckl"));
  assert.ok(extRows[5].textContent.includes("claude") && extRows[5].textContent.includes("mac24 · proc-201"));
  assert.ok(extRows[5].textContent.includes("仅观察"));

  assert.ok(view.container.textContent.includes("其他终端 (6)"));
  await view.unmount();
});

// ---------------------------------------------------------------------------
// Terminal first: the live interactive terminal is the input
// ---------------------------------------------------------------------------

/** The screen section and the input mode it reports to the console. */
const screenInputMode = (view: MountedConsole) =>
  view.container
    .find("terminal screen section", (el) => el.nodeName === "SECTION" && el.hasAttribute("data-input-mode"))
    .getAttribute("data-input-mode");
const draftFields = (view: MountedConsole) =>
  view.container.findAll((el) => el.getAttribute("aria-label") === DRAFT_LABEL);

test("terminal first: a connecting interactive terminal is the input, with no composer box beside it", async () => {
  const host = terminalHost(["t1"]);
  host.listed = [{ ...discoveredTerminal("t1"), labels: {} }];
  const view = await mountConsole(host, "t1", { liveTerminal: "connecting" });

  assert.equal(screenInputMode(view), "connecting");
  assert.equal(draftFields(view).length, 0, "no outer draft box");
  assert.equal(view.container.findAll((el) => el.hasAttribute("data-composer-send")).length, 0, "no Send");
  assert.equal(stopButtons(view).length, 0, "no composer Stop");
  assert.equal(view.container.findAll((el) => el.hasAttribute("data-quick-key-bar")).length, 1, "quick keys under the terminal");
  assert.ok(view.container.textContent.includes("等待队列"), "the queue strip stays");
  assert.equal(boundGuard(view), guardOfTurn(0), "the queue card still carries the screen guard");
  const section = view.container.find("screen", (el) => el.hasAttribute("data-input-mode"));
  assert.match(section.getAttribute("class") ?? "", /min-h-\[max\(320px,60dvh\)\]/, "the terminal takes the room");
  await view.unmount();
});

test("terminal first: the composer is the fallback for an attach that failed, an observe-only carrier and an exited terminal", async () => {
  // The live screen failed to come up.
  const failedHost = terminalHost(["t1"]);
  failedHost.listed = [{ ...discoveredTerminal("t1"), labels: {} }];
  const failed = await mountConsole(failedHost, "t1");
  assert.equal(screenInputMode(failed), "fallback");
  assert.equal(draftFields(failed).length, 1, "failed attach: the composer is back");
  const section = failed.container.find("screen", (el) => el.hasAttribute("data-input-mode"));
  assert.match(section.getAttribute("class") ?? "", /min-h-\[260px\] md:min-h-\[320px\]/);
  await failed.unmount();

  // Observe-only carrier: its terminal takes no keys even while connecting,
  // so the composer card (read-only for such a carrier) says why.
  const observeHost = terminalHost(["t1"]);
  observeHost.listed = [{ ...discoveredTerminal("t1"), labels: { "spawn.control": "observe_only" } }];
  const observe = await mountConsole(observeHost, "t1", { liveTerminal: "connecting" });
  assert.equal(screenInputMode(observe), "fallback");
  assert.equal(observe.container.findAll((el) => el.hasAttribute("data-quick-key-bar")).length, 0);
  assert.ok(observe.container.textContent.includes("等待队列"), "observe-only: the composer card is shown");
  await observe.unmount();

  // Exited terminal: messages queue through the composer.
  const exitedHost = terminalHost(["t1"]);
  exitedHost.snapshotFor = (address, turn) => ({
    ...snapshotOf(address, turn),
    live_state: { state: "exited", cause: { kind: "code", code: 0 } },
  });
  const exited = await mountConsole(exitedHost, "t1", { liveTerminal: "connecting" });
  assert.equal(screenInputMode(exited), "fallback");
  assert.equal(draftFields(exited).length, 1, "exited: the composer is the input");
  await exited.unmount();
});

test("the snapshot screen stays on its bottom rows (the agent's prompt) unless the operator scrolled up", async () => {
  const host = terminalHost(["t1", "t2"]);
  const view = await mountConsole(host, "t1");
  const screen = view.viewport();
  const geometry = screen as unknown as { scrollHeight: number; clientHeight: number; scrollTop: number };
  geometry.clientHeight = 200;
  geometry.scrollHeight = 2400;
  const refresh = async () => {
    host.actElsewhere("t1");
    await view.click(view.button(REFRESH));
    await settle();
  };

  await refresh();
  assert.equal(geometry.scrollTop, 2400, "an updated screen lands on its bottom rows");

  // The operator scrolls up to read: updates leave the view where it is.
  geometry.scrollTop = 600;
  fire(screen, "scroll");
  geometry.scrollHeight = 2600;
  await refresh();
  assert.equal(geometry.scrollTop, 600, "a manual scroll-up is respected");

  // Back near the bottom (within the slack), the screen follows again.
  geometry.scrollTop = 2600 - 200 - 20;
  fire(screen, "scroll");
  await refresh();
  assert.equal(geometry.scrollTop, 2600, "near the bottom it follows new output");

  // Scrolled up, then another terminal is selected: it opens on its bottom.
  geometry.scrollTop = 0;
  fire(screen, "scroll");
  await view.click(view.terminal("t2"));
  await settle();
  assert.equal(view.viewport(), screen, "the same screen element shows the new terminal");
  assert.equal(geometry.scrollTop, 2600, "a newly selected terminal opens on its bottom rows");

  const panelSource = readFileSync(new URL("../src/components/agents/AgentScreenPanel.tsx", import.meta.url), "utf8");
  assert.ok(!panelSource.includes("scroll-smooth"), "a smooth scroll would unpin itself mid-animation");
  await view.unmount();
});

test("a reload restores the terminal draft and retry key without sending it", async () => {
  const originalSession = Object.getOwnPropertyDescriptor(window, "sessionStorage");
  const store = new Map<string, string>();
  Object.defineProperty(window, "sessionStorage", { configurable: true, value: {
    getItem: (key: string) => store.get(key) ?? null,
    setItem: (key: string, value: string) => store.set(key, value),
  } });
  try {
    const host = terminalHost(["t1", "t2"]);
    const first = await mountConsole(host, "t1");
    await first.type(first.field(DRAFT_LABEL), "pending");
    const key = heldKey(first);
    await first.unmount();
    const other = await mountConsole(host, "t2");
    assert.equal(other.field(DRAFT_LABEL).value, "");
    await other.unmount();
    const restored = await mountConsole(host, "t1");
    assert.equal(restored.field(DRAFT_LABEL).value, "pending");
    assert.equal(heldKey(restored), key);
    assert.deepEqual(dispatchKeys(host), []);
    host.holdingActions = true;
    await restored.click(restored.button(SEND_BUTTON));
    await restored.unmount();
    const replay = await mountConsole(host, "t1");
    await replay.click(replay.button(SEND_BUTTON));
    assert.deepEqual(dispatchKeys(host), [key, key]);
    assert.equal(host.guard("t1"), host.guardAfter(1));
    await replay.unmount();
    host.releaseActions();
    const retry = await mountConsole(host, "t1");
    await retry.type(retry.field(DRAFT_LABEL), "changed");
    await retry.click(retry.button(SEND_BUTTON));
    assert.notEqual(dispatchKeys(host)[2], key);
    assert.equal(host.conflicts(), 0);
    await retry.unmount();
    const sent = await mountConsole(host, "t1");
    assert.equal(sent.field(DRAFT_LABEL).value, "");
    await sent.unmount();
  } finally {
    if (originalSession) Object.defineProperty(window, "sessionStorage", originalSession);
    else Reflect.deleteProperty(window, "sessionStorage");
    window.localStorage.clear();
  }
});

test("#739 two projects, two accounts, two sessions alternating input, folded paste, multi-tab sync and reload isolate drafts without auto-sending", async () => {
  const { setServeToken } = await import("../src/api.ts");
  const { reloadOnceForChunkLoadError } = await import("../src/chunkReloadGuard.ts");
  const { draftIdentityScope, draftStorageKey, draftBlocks } = await import("../src/composerErgonomics.ts");
  window.localStorage.clear();
  try {
    const host = terminalHost(["t1", "t2"]);
    host.listed = [discoveredTerminal("t1", "/proj-alpha"), discoveredTerminal("t2", "/proj-alpha")];
    // Account A, Project Alpha: alternate t1 (with folded paste) and t2.
    setServeToken("tok-account-alpha");
    const acctAProj1 = await mountConsole(host, "t1");
    await acctAProj1.type(acctAProj1.field(DRAFT_LABEL), "A-alpha-t1");
    const bigPaste = "line-of-log-payload\n".repeat(2_000); // > 32 KiB
    fire(acctAProj1.field(DRAFT_LABEL), "paste", {
      clipboardData: { getData: () => bigPaste },
    });
    await settle();
    assert.equal(
      acctAProj1.container.findAll((el) => el.hasAttribute("data-folded-paste")).length,
      1,
      "large paste folds into chip",
    );
    await acctAProj1.click(acctAProj1.terminal("t2"));
    assert.equal(acctAProj1.field(DRAFT_LABEL).value, "", "switching to t2 starts clean");
    assert.equal(acctAProj1.container.findAll((el) => el.hasAttribute("data-folded-paste")).length, 0);
    await acctAProj1.type(acctAProj1.field(DRAFT_LABEL), "A-alpha-t2");
    await acctAProj1.click(acctAProj1.terminal("t1"));
    assert.equal(acctAProj1.field(DRAFT_LABEL).value, "A-alpha-t1", "switching back to t1 restores t1 draft");
    assert.equal(
      acctAProj1.container.findAll((el) => el.hasAttribute("data-folded-paste")).length,
      1,
      "switching back to t1 restores folded paste chip",
    );

    // Multi-tab sync via storage event on the same scope (never auto-sends).
    const scopeA = {
      identity: draftIdentityScope("tok-account-alpha", "operator"),
      project: "local|/proj-alpha",
      session: "t1",
    };
    const keyA = draftStorageKey(scopeA);
    const syncedValue = JSON.stringify({
      version: 2,
      id: "webq-tab2-sync",
      ...scopeA,
      blocks: draftBlocks("A-alpha-t1-from-tab2", []),
      updatedAtMs: Date.now() + 60_000,
    });
    window.localStorage.setItem(keyA, syncedValue);
    window.deliver(
      {
        type: "storage",
        target: window,
        bubbles: false,
        cancelable: false,
        defaultPrevented: false,
        timeStamp: performance.now(),
        preventDefault() {},
        stopPropagation() {},
        key: keyA,
        newValue: syncedValue,
      } as unknown as MiniEvent,
      false,
    );
    await settle();
    assert.equal(acctAProj1.field(DRAFT_LABEL).value, "A-alpha-t1-from-tab2", "multi-tab storage sync updates composer");
    assert.deepEqual(dispatchKeys(host), [], "multi-tab sync never auto-sends");
    await acctAProj1.unmount();

    // Account A, Project Beta (same terminal address in a different workspace): isolated from Project Alpha.
    host.listed = [discoveredTerminal("t1", "/proj-beta"), discoveredTerminal("t2", "/proj-beta")];
    const acctAProj2 = await mountConsole(host, "t1");
    assert.equal(acctAProj2.field(DRAFT_LABEL).value, "", "proj-beta does not see proj-alpha draft");
    await acctAProj2.type(acctAProj2.field(DRAFT_LABEL), "A-beta-t1");
    await acctAProj2.unmount();

    // Account B, Project Alpha: isolated from Account A.
    host.listed = [discoveredTerminal("t1", "/proj-alpha"), discoveredTerminal("t2", "/proj-alpha")];
    setServeToken("tok-account-beta");
    const acctBProj1 = await mountConsole(host, "t1");
    assert.equal(acctBProj1.field(DRAFT_LABEL).value, "", "account B does not see account A draft");
    await acctBProj1.type(acctBProj1.field(DRAFT_LABEL), "B-alpha-t1");
    await acctBProj1.unmount();

    // Resource-version auto-refresh reloads once and restores Account A / Project Alpha without auto-sending.
    let reloaded = 0;
    assert.equal(
      reloadOnceForChunkLoadError("build-v2", window.sessionStorage, () => {
        reloaded += 1;
      }),
      true,
    );
    assert.equal(reloaded, 1);
    setServeToken("tok-account-alpha");
    const afterRefresh = await mountConsole(host, "t1");
    assert.equal(afterRefresh.field(DRAFT_LABEL).value, "A-alpha-t1-from-tab2");
    await afterRefresh.click(afterRefresh.terminal("t2"));
    assert.equal(afterRefresh.field(DRAFT_LABEL).value, "A-alpha-t2");
    assert.deepEqual(dispatchKeys(host), [], "restored drafts never auto-send");
    await afterRefresh.unmount();
  } finally {
    setServeToken(null);
    window.localStorage.clear();
    window.sessionStorage.clear();
  }
});

test("#739 offline submit, server-succeeded-but-response-lost, and overnight reconnect deliver exactly once", async () => {
  window.localStorage.clear();
  try {
    const host = terminalHost(["t1", "t2"]);
    // Evening: leave an unsent draft on t2, then explicitly submit on t1 where
    // the server commits and executes but the response is lost mid-flight.
    const evening = await mountConsole(host, "t2");
    await evening.type(evening.field(DRAFT_LABEL), "unsent morning notes");
    await evening.click(evening.terminal("t1"));
    await evening.type(evening.field(DRAFT_LABEL), "run overnight release gate");
    const expectedKey = heldKey(evening);

    host.dropResponseAfterCommit = true;
    await evening.click(evening.button(SEND_BUTTON));
    assert.equal(host.executions("t1"), 1, "server executed once before response dropped");
    assert.equal(
      evening.container.findAll((el) => el.hasAttribute("data-pending-entry")).length,
      1,
      "submitted message recorded in pending outbox",
    );
    assert.equal(evening.field(DRAFT_LABEL).value, "", "composer cleared after moving to pending outbox");

    // Simulate overnight offline state and reload while still offline.
    host.networkOffline = true;
    await evening.unmount();

    const offlineReload = await mountConsole(host, "t1");
    assert.equal(
      offlineReload.container.findAll((el) => el.hasAttribute("data-pending-entry")).length,
      1,
      "pending outbox survives offline reload",
    );
    assert.equal(host.executions("t1"), 1, "no duplicate execution while offline");
    await offlineReload.unmount();

    // Next morning: network returns; reload + online event flush with the SAME idempotency key.
    host.networkOffline = false;
    const morning = await mountConsole(host, "t1");
    window.deliver(
      {
        type: "online",
        target: window,
        bubbles: false,
        cancelable: false,
        defaultPrevented: false,
        timeStamp: performance.now(),
        preventDefault() {},
        stopPropagation() {},
      } as unknown as MiniEvent,
      false,
    );
    await settle();

    // Verify receipt, exact single execution, and delivered queue state.
    assert.equal(
      morning.container.findAll((el) => el.hasAttribute("data-pending-entry")).length,
      0,
      "pending outbox cleared once server receipt arrives",
    );
    assert.ok(
      said(morning, "status").some((msg) => msg.includes("#1") && msg.includes("重复提交已合并")),
      `expected deduplicated receipt, got ${JSON.stringify(said(morning, "status"))}`,
    );
    assert.deepEqual(dispatchKeys(host), [expectedKey, expectedKey], "retry reused exact idempotency key");
    assert.equal(host.executions("t1"), 1, "delivered and executed EXACTLY ONCE");
    assert.equal(host.queueItems("t1").length, 1);
    assert.equal(host.queueItems("t1")[0].status, "delivered");

    // Unsent draft on t2 is still intact and NEVER auto-sent.
    await morning.click(morning.terminal("t2"));
    assert.equal(morning.field(DRAFT_LABEL).value, "unsent morning notes");
    assert.equal(host.executions("t2"), 0, "unsent draft on t2 never auto-sent");
    await morning.unmount();
  } finally {
    window.localStorage.clear();
    window.sessionStorage.clear();
  }
});

test("#739 target change, read-only switch, logout and token rotation block misdelivery and allow text recovery", async () => {
  const { setServeToken } = await import("../src/api.ts");
  window.localStorage.clear();
  try {
    const host = terminalHost(["t1"]);
    setServeToken("tok-op-v1");
    const first = await mountConsole(host, "t1");
    await first.type(first.field(DRAFT_LABEL), "sensitive deploy command");
    host.networkOffline = true;
    await first.click(first.button(SEND_BUTTON));
    assert.equal(first.container.findAll((el) => el.hasAttribute("data-pending-entry")).length, 1);
    assert.equal(host.executions("t1"), 0);
    await first.unmount();

    // 1. Token rotation (tok-op-v1 -> tok-op-v2) never cross-wires or auto-sends tok-op-v1's message.
    host.networkOffline = false;
    setServeToken("tok-op-v2");
    const rotated = await mountConsole(host, "t1");
    assert.equal(rotated.container.findAll((el) => el.hasAttribute("data-pending-entry")).length, 0);
    assert.equal(host.executions("t1"), 0, "rotated token must not send old token's pending message");
    await rotated.unmount();

    // 2. Read-only switch never leaks or auto-sends operator's pending message.
    setServeToken("tok-op-v1");
    const viewer = await mountConsole(host, "t1", {
      role: { kind: "viewer", expiresAtMs: Date.now() + 60_000 },
    });
    assert.equal(host.executions("t1"), 0, "viewer must not send operator's pending message");
    await viewer.unmount();

    // 3. Target owner_session changed while offline -> auto-delivery BLOCKED, original text recoverable!
    host.listed = [
      {
        ...discoveredTerminal("t1"),
        origin: {
          kind: "spawn_managed",
          owner_session: "sess-REPLACED",
          terminal_name: "spawn-t1",
          workspace: "/repo",
        },
      },
    ];
    const targetChanged = await mountConsole(host, "t1");
    window.deliver(
      {
        type: "online",
        target: window,
        bubbles: false,
        cancelable: false,
        defaultPrevented: false,
        timeStamp: performance.now(),
        preventDefault() {},
        stopPropagation() {},
      } as unknown as MiniEvent,
      false,
    );
    await settle();
    assert.equal(host.executions("t1"), 0, "target change blocks misdelivery with ZERO execution");
    const blockedEntry = targetChanged.container.find(
      "blocked pending entry",
      (el) => el.getAttribute("data-pending-state") === "blocked_target",
    );
    assert.ok(blockedEntry, "pending entry marked blocked_target");
    const recoverBtn = targetChanged.container.find(
      "recover text button",
      (el) => el.hasAttribute("data-pending-recover"),
    );
    await targetChanged.click(recoverBtn);
    assert.equal(
      targetChanged.field(DRAFT_LABEL).value,
      "sensitive deploy command",
      "operator recovers exact original text",
    );
    await targetChanged.unmount();
  } finally {
    setServeToken(null);
    window.localStorage.clear();
  }
});

test("#739 blocked or full browser storage warns non-persisted and provides Copy action", async () => {
  const originalLocal = Object.getOwnPropertyDescriptor(window, "localStorage");
  const originalSession = Object.getOwnPropertyDescriptor(window, "sessionStorage");
  const originalClipboard = Object.getOwnPropertyDescriptor(navigator, "clipboard");
  let copied = "";
  Object.defineProperty(navigator, "clipboard", {
    configurable: true,
    value: {
      writeText: async (text: string) => {
        copied = text;
      },
    },
  });
  Object.defineProperty(window, "localStorage", {
    configurable: true,
    value: {
      getItem: () => null,
      setItem: () => {
        throw new Error("QuotaExceededError");
      },
      removeItem: () => undefined,
      clear: () => undefined,
    },
  });
  Object.defineProperty(window, "sessionStorage", {
    configurable: true,
    get() {
      throw new Error("SecurityError");
    },
  });
  try {
    const host = terminalHost(["t1"]);
    const view = await mountConsole(host, "t1");
    await view.type(view.field(DRAFT_LABEL), "draft under full storage");
    const warning = view.container.find(
      "storage warning banner",
      (el) => el.hasAttribute("data-draft-storage-warning"),
    );
    assert.ok(warning.textContent.includes("未持久化"), "shows non-persisted warning");
    const copyBtn = view.container.find(
      "copy draft button",
      (el) => el.hasAttribute("data-draft-copy"),
    );
    await view.click(copyBtn);
    assert.equal(copied, "draft under full storage", "Copy action copies full draft text");
    await view.unmount();
  } finally {
    if (originalLocal) Object.defineProperty(window, "localStorage", originalLocal);
    if (originalSession) Object.defineProperty(window, "sessionStorage", originalSession);
    if (originalClipboard) Object.defineProperty(navigator, "clipboard", originalClipboard);
    else Reflect.deleteProperty(navigator, "clipboard");
  }
});

test("#739 switching sessions mid-flush never cross-writes storage and drains the new session; read-only discard clears owning bucket", async () => {
  const { setServeToken } = await import("../src/api.ts");
  const { draftIdentityScope, readPendingAgentEntries } = await import("../src/composerErgonomics.ts");
  window.localStorage.clear();
  try {
    const host = terminalHost(["t1", "t2"]);
    setServeToken("tok-race-test");
    const offline = await mountConsole(host, "t1");
    host.networkOffline = true;
    await offline.type(offline.field(DRAFT_LABEL), "pending for t1");
    await offline.click(offline.button(SEND_BUTTON));
    await offline.unmount();

    host.networkOffline = false;
    const offlineT2 = await mountConsole(host, "t2");
    host.networkOffline = true;
    await offlineT2.type(offlineT2.field(DRAFT_LABEL), "pending for t2");
    await offlineT2.click(offlineT2.button(SEND_BUTTON));
    assert.equal(host.executions("t1"), 0);
    assert.equal(host.executions("t2"), 0);
    await offlineT2.unmount();

    // Reconnect with held actions so t1's auto-flush stays in-flight while user switches to t2.
    host.networkOffline = false;
    host.holdingActions = true;
    const view = await mountConsole(host, "t1");
    assert.equal(host.deliveries.length, 1, "t1 auto-flush is in-flight");
    await view.click(view.terminal("t2"));
    assert.equal(
      view.container.findAll((el) => el.hasAttribute("data-pending-entry")).length,
      1,
      "t2 displays its own pending entry while t1 flush is in-flight",
    );

    // Release t1's in-flight flush: t1 finishes in its own bucket and queued follow-up flushes t2.
    host.releaseActions();
    await settle();
    await settle();
    assert.equal(host.executions("t1"), 1, "t1 delivered exactly once");
    assert.equal(host.executions("t2"), 1, "t2 queued follow-up flush delivered exactly once");
    assert.equal(
      view.container.findAll((el) => el.hasAttribute("data-pending-entry")).length,
      0,
      "t2 pending strip clears after delivery",
    );
    const id = draftIdentityScope("tok-race-test", "operator");
    assert.deepEqual(
      readPendingAgentEntries(window.localStorage, { identity: id, project: "local|/repo", session: "t1" }),
      [],
    );
    assert.deepEqual(
      readPendingAgentEntries(window.localStorage, { identity: id, project: "local|/repo", session: "t2" }),
      [],
    );

    // Same-tab read-only downgrade: Discard removes the entry from its owning operator bucket.
    host.networkOffline = true;
    await view.type(view.field(DRAFT_LABEL), "operator pending before readonly");
    await view.click(view.button(SEND_BUTTON));
    assert.equal(
      readPendingAgentEntries(window.localStorage, { identity: id, project: "local|/repo", session: "t2" }).length,
      1,
    );
    host.networkOffline = false;
    host.nextQueueError = {
      status: 403,
      body: { error: "read-only viewer session cannot mutate" },
    };
    const retryBtn = view.container.find("retry pending", (el) => el.hasAttribute("data-pending-retry"));
    await view.click(retryBtn);
    const discardBtn = view.container.find("discard pending", (el) => el.hasAttribute("data-pending-discard"));
    await view.click(discardBtn);
    assert.deepEqual(
      readPendingAgentEntries(window.localStorage, { identity: id, project: "local|/repo", session: "t2" }),
      [],
      "discard under same-tab read-only downgrade clears the owning operator storage bucket",
    );
    await view.unmount();
  } finally {
    setServeToken(null);
    window.localStorage.clear();
  }
});
