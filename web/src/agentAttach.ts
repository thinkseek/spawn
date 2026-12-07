// Pure observe-only attach session core for Issue #452 PR 2B (Track 2B,
// Umbrella #263): ticket/URL helpers, strict server-message parsers, the
// ack credit tracker, close/HTTP classification, bounded reconnect policy,
// and an injectable state-machine controller.
//
// This module imports neither React nor the DOM nor @xterm/xterm, so the whole
// state machine is deterministic under `node --test` with fake timers and
// fake sockets. The browser adapter lives in
// `components/agents/AgentObserveViewport.tsx`.
//
// Protocol truth: `crates/spawn-cli/src/serve/attach.rs`
//   * ticket POST `/api/agents/<address>/attach-ticket` accepts an optional
//     JSON body `{"mode":"observe"|"interactive"}` (empty/missing = observe,
//     backward compatible) and returns
//     `{ ticket, subprotocol:"spawn-terminal.v1", protocol, mode,
//        expires_in_secs:30 }`; interactive requires a mutating principal and
//     a controllable target (viewer -> 403, observe_only carrier -> 409);
//   * the WS upgrade offers `spawn-terminal.v1` plus
//     `spawn-attach-ticket-<ticket>` protocol entry and the server echoes ONLY
//     `spawn-terminal.v1`; the WS query carries `?cols=&rows=` grid hints;
//   * the first server text frame is `{type:"ready",mode,address,cols,rows}`
//     (a `size` frame may follow on resize);
//   * server binary frames are raw PTY output bytes and each adds its length
//     to the server's `pending_ack`; in BOTH modes the client may send
//     `{"type":"ack","bytes":n}` with integer `1 <= n <= pending_ack`
//     (u32); anything else -> close 1008; client binary -> close 1008;
//   * in `interactive` mode only, the client may additionally send
//     `{"type":"input","data":"<utf8>"}` (non-empty, <= 64 KiB UTF-8) and
//     `{"type":"resize","cols":2..=500,"rows":2..=200}`; the server forwards
//     them as herdr WIRE_DATA/WIRE_RESIZE. In observe mode those frames are
//     policy-rejected with close 1008;
//   * herdr/terminal exit -> close 1000 after queued output; drain/restart
//     -> 1012; policy/protocol failures -> 1008/1002/1007/1009.

import { validateTerminalAddress } from "./agentRuntime.ts";
import { tr, type Locale } from "./i18n.ts";

export const ATTACH_WS_PROTOCOL = "spawn-terminal.v1";
export const ATTACH_TICKET_PROTOCOL_PREFIX = "spawn-attach-ticket-";
/** The ticket-response `protocol` discriminator emitted by the Rust ticket
 * endpoint (`crates/spawn-cli/src/serve/attach.rs` ticket JSON body). */
export const ATTACH_TICKET_KIND_PROTOCOL = "spawn-attach-ticket";

/** Attach interaction mode, mirroring the Rust `AttachMode` ADT and the
 * gateway `mode` query contract. `observe` is the historical read-only stream;
 * `interactive` is the ttyd-style bidirectional PTY session. */
export type AttachMode = "observe" | "interactive";

export const ATTACH_MODE_OBSERVE: AttachMode = "observe";
export const ATTACH_MODE_INTERACTIVE: AttachMode = "interactive";

/** Maximum UTF-8 byte length of one client `input.data` frame (must match the
 * Rust `MAX_INPUT_DATA_BYTES` / gateway `MAX_ATTACH_INPUT_PAYLOAD`). */
export const ATTACH_INPUT_MAX_UTF8_BYTES = 64 * 1024;
/** Browser-driven resize bounds enforced by the Rust session parser. */
export const ATTACH_RESIZE_COLS_MIN = 2;
export const ATTACH_RESIZE_COLS_MAX = 500;
export const ATTACH_RESIZE_ROWS_MIN = 2;
export const ATTACH_RESIZE_ROWS_MAX = 200;

const utf8Encoder = new TextEncoder();

/** UTF-8 byte length of a JS string (the wire limit is on bytes, not chars). */
export function utf8ByteLength(text: string): number {
  return utf8Encoder.encode(text).byteLength;
}

export function isAttachMode(value: unknown): value is AttachMode {
  return value === ATTACH_MODE_OBSERVE || value === ATTACH_MODE_INTERACTIVE;
}

/** Maximum automatic reconnect attempts per live budget. A `ready` frame
 * resets the budget, so a long-lived session that drops later gets a fresh
 * six-attempt sequence. Manual Retry always starts a fresh budget. */
export const ATTACH_MAX_ATTEMPTS = 6;
export const ATTACH_BACKOFF_BASE_MS = 250;
export const ATTACH_BACKOFF_CAP_MS = 8_000;
export const ATTACH_JITTER_MAX_MS = 250;
export const ATTACH_CONNECT_TIMEOUT_MS = 12_000;

export const ATTACH_CLOSE_NORMAL = 1000;

export const ATTACH_ACK_FRAME_TYPE = "ack" as const;

// ---------------------------------------------------------------------------
// State ADT
// ---------------------------------------------------------------------------

export type AttachStateKind =
  | "idle"
  | "connecting"
  | "live"
  | "reconnecting"
  | "fallback";

/** Structured reason for the current state. Failure reasons double as the
 * `data-attach-reason` hook and the bilingual fallback copy key. */
export type AttachReason =
  | "idle"
  | "connecting"
  | "ready"
  | "terminal_exited"
  | "policy_closed"
  | "protocol_error"
  | "drain"
  | "service_restart"
  | "bad_gateway"
  | "internal_error"
  | "going_away"
  | "abnormal_closure"
  | "ticket_unauthorized"
  | "ticket_forbidden"
  | "ticket_not_found"
  | "ticket_rate_limited"
  | "ticket_unavailable"
  | "ticket_server_error"
  | "ticket_bad_request"
  | "network_error"
  | "retries_exhausted"
  | "canceled";

export interface AttachConnectionState {
  kind: AttachStateKind;
  reason: AttachReason;
  /** Whether the manual Retry control is offered for this state. */
  canRetry: boolean;
  /** 1-based attempt currently running / about to run; 0 when idle/live. */
  attempt: number;
  maxAttempts: number;
  /** Backoff delay scheduled before the next automatic attempt. */
  delayMs?: number;
  /** Reconnect is paused because the document is hidden. */
  pausedHidden?: boolean;
  /** Grid dimensions from the latest ready/size frame. */
  cols?: number;
  rows?: number;
  /** Confirmed session mode from the ticket/ready frame (drives input gating). */
  mode?: AttachMode;
  /** Optional machine-readable detail (close reason / HTTP status / error). */
  detail?: string;
}

export const IDLE_ATTACH_STATE: AttachConnectionState = {
  kind: "idle",
  reason: "idle",
  canRetry: false,
  attempt: 0,
  maxAttempts: ATTACH_MAX_ATTEMPTS,
};

// ---------------------------------------------------------------------------
// Ticket / URL / protocol helpers
// ---------------------------------------------------------------------------

export interface AttachLocation {
  protocol: string;
  host: string;
}

export interface AttachTicketResponse {
  ticket: string;
  subprotocol?: string;
  protocol?: string;
  mode: AttachMode;
  expires_in_secs?: number;
}

/** POST endpoint that mints a one-shot observe ticket. */
export function attachTicketPath(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address for attach ticket: ${JSON.stringify(address)}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/attach-ticket`;
}

/** WebSocket upgrade path for the observe stream. */
export function attachStreamPath(address: string): string {
  if (!validateTerminalAddress(address)) {
    throw new Error(`invalid terminal address for attach stream: ${JSON.stringify(address)}`);
  }
  return `/api/agents/${encodeURIComponent(address)}/attach`;
}

/** Build the ws/wss URL for the attach stream. The optional initial grid hint
 * (`cols`/`rows`) is forwarded as query parameters so an interactive session
 * opens the PTY at the viewport's computed full-grid size before the first
 * resize frame; observe sessions ignore the hint for PTY sizing. */
export function attachWebSocketUrl(
  location: AttachLocation,
  address: string,
  grid?: { cols?: number; rows?: number },
): string {
  const scheme = location.protocol === "https:" || location.protocol === "wss:" ? "wss:" : "ws:";
  let url = `${scheme}//${location.host}${attachStreamPath(address)}`;
  const cols = grid?.cols;
  const rows = grid?.rows;
  if (
    typeof cols === "number" && Number.isInteger(cols) && cols > 0 &&
    typeof rows === "number" && Number.isInteger(rows) && rows > 0
  ) {
    url += `?cols=${cols}&rows=${rows}`;
  }
  return url;
}

/** The exact subprotocol offer list: the stable protocol first, then the
 * one-shot ticket entry the server validates. */
export function attachSubprotocols(ticket: string): readonly [string, string] {
  if (typeof ticket !== "string" || ticket.length === 0) {
    throw new Error("attach ticket must be a non-empty string");
  }
  return [ATTACH_WS_PROTOCOL, `${ATTACH_TICKET_PROTOCOL_PREFIX}${ticket}`];
}

// ---------------------------------------------------------------------------
// Strict server-message parsers
// ---------------------------------------------------------------------------

export function isPositiveInteger(value: unknown): value is number {
  return typeof value === "number" && Number.isInteger(value) && value > 0;
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

/**
 * R3 P2-3: the ticket rides as a single `Sec-WebSocket-Protocol` token
 * entry (`spawn-attach-ticket-<ticket>`), so the ticket itself must be one
 * RFC 7230 `token` (the exact grammar the Author R3 brief prescribes). The
 * class rejects `/`, `=`, `:`, `;`, `,`, `?`, `@`, parentheses/brackets/braces,
 * quotes, backslash, whitespace and controls. The Rust minter
 * (`mint_ticket_token`) emits unpadded URL-safe base64
 * (`[A-Za-z0-9_-]{43}`), a strict subset of this grammar; the E2E fixture's
 * `fixture-ticket-452-<n>-<hex>` tokens are a subset too.
 */
const ATTACH_TICKET_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

/**
 * Strictly validate the attach-ticket POST body. This is the ONE shared
 * parser used by both the HTTP API client (`agentRuntimeApi`) and the
 * controller before it builds the subprotocol offer. The Rust endpoint emits
 * exactly `{ ticket, subprotocol:"spawn-terminal.v1",
 * protocol:"spawn-attach-ticket", mode:"observe", expires_in_secs:30 }`;
 * any drift — missing discriminator, a non-token ticket (slash/separator
 * chars), or a non-integer/non-positive TTL — fails closed as a protocol
 * error instead of opening a socket with a malformed offer.
 */
export function parseAttachTicketResponse(raw: unknown): AttachTicketResponse | null {
  if (!isRecord(raw)) return null;
  const { ticket, subprotocol, protocol, mode, expires_in_secs } = raw;
  if (typeof ticket !== "string" || ticket.length === 0) return null;
  // The ticket is embedded in a Sec-WebSocket-Protocol token entry; enforce
  // the full RFC 7230 token grammar rather than only rejecting whitespace
  // and commas (R3 P2-3: `/` and other separator characters are rejected).
  if (!ATTACH_TICKET_TOKEN_RE.test(ticket)) return null;
  if (subprotocol !== ATTACH_WS_PROTOCOL) return null;
  if (protocol !== ATTACH_TICKET_KIND_PROTOCOL) return null;
  // Both modes are valid ticket envelopes; the controller requests a mode
  // and the server echoes the minted one (observe is the default for old
  // backends/clients and for read-only principals).
  if (!isAttachMode(mode)) return null;
  // R3 P2-3: the TTL is an integer second count; fractional values such as
  // 1.5 cannot be honored by the one-shot ticket expiry contract.
  if (!isPositiveInteger(expires_in_secs)) {
    return null;
  }
  return { ticket, subprotocol, protocol, mode, expires_in_secs };
}

export interface AttachReadyMessage {
  type: "ready";
  mode: AttachMode;
  address: string;
  cols: number;
  rows: number;
}

export interface AttachSizeMessage {
  type: "size";
  cols: number;
  rows: number;
}

/** Parse and validate a `ready` frame. Malformed frames return null and are
 * ignored by the controller (the server never sends them). */
export function parseReadyMessage(raw: unknown): AttachReadyMessage | null {
  if (!isRecord(raw) || raw.type !== "ready") return null;
  if (!isAttachMode(raw.mode)) return null;
  if (typeof raw.address !== "string" || raw.address.length === 0) return null;
  if (!isPositiveInteger(raw.cols) || !isPositiveInteger(raw.rows)) return null;
  return {
    type: "ready",
    mode: raw.mode,
    address: raw.address,
    cols: raw.cols,
    rows: raw.rows,
  };
}

/** Parse and validate a `size` frame. */
export function parseSizeMessage(raw: unknown): AttachSizeMessage | null {
  if (!isRecord(raw) || raw.type !== "size") return null;
  if (!isPositiveInteger(raw.cols) || !isPositiveInteger(raw.rows)) return null;
  return { type: "size", cols: raw.cols, rows: raw.rows };
}

/** Parse a raw WS text payload (JSON string). Unparseable / unknown shapes
 * return null; callers ignore them rather than tearing the session down. */
export function parseAttachTextMessage(text: string): AttachReadyMessage | AttachSizeMessage | null {
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    return null;
  }
  return parseReadyMessage(parsed) ?? parseSizeMessage(parsed);
}

/** Build the ONLY client frame this observe session is allowed to send. */
export function buildAckFrame(bytes: number): { type: "ack"; bytes: number } {
  if (!isPositiveInteger(bytes)) {
    throw new Error(`ack bytes must be a positive integer, got ${String(bytes)}`);
  }
  return { type: ATTACH_ACK_FRAME_TYPE, bytes };
}

/** Build a native stdin frame for an interactive session. The payload is the
 * exact UTF-8 string xterm produced (keystrokes, paste, IME composition,
 * control chords); the wire limit is 64 KiB of UTF-8 bytes and the payload
 * must be non-empty. Throws on invalid input so the controller never sends a
 * frame the Rust parser would answer with 1008. */
export function buildInputFrame(data: string): { type: "input"; data: string } {
  if (typeof data !== "string" || data.length === 0) {
    throw new Error("input data must be a non-empty string");
  }
  const bytes = utf8ByteLength(data);
  if (bytes > ATTACH_INPUT_MAX_UTF8_BYTES) {
    throw new Error(`input data is ${bytes} UTF-8 bytes; limit is ${ATTACH_INPUT_MAX_UTF8_BYTES}`);
  }
  return { type: "input", data };
}

/** Build a grid-resize frame for an interactive session. The Rust session
 * enforces cols 2..=500 and rows 2..=200; the viewport clamps its computed
 * grid to the same ranges before calling this. */
export function buildResizeFrame(cols: number, rows: number): {
  type: "resize";
  cols: number;
  rows: number;
} {
  if (
    !Number.isInteger(cols) || cols < ATTACH_RESIZE_COLS_MIN || cols > ATTACH_RESIZE_COLS_MAX ||
    !Number.isInteger(rows) || rows < ATTACH_RESIZE_ROWS_MIN || rows > ATTACH_RESIZE_ROWS_MAX
  ) {
    throw new Error(`resize bounds are cols ${ATTACH_RESIZE_COLS_MIN}..=${ATTACH_RESIZE_COLS_MAX} and rows ${ATTACH_RESIZE_ROWS_MIN}..=${ATTACH_RESIZE_ROWS_MAX}, got ${cols}x${rows}`);
  }
  return { type: "resize", cols, rows };
}

/** Clamp a computed viewport grid to the protocol resize bounds. */
export function clampAttachGrid(cols: number, rows: number): { cols: number; rows: number } {
  return {
    cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))),
    rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))),
  };
}

// ---------------------------------------------------------------------------
// Ack credit tracker
// ---------------------------------------------------------------------------

/**
 * Mirrors the server's per-session `pending_ack` accounting on the client.
 *
 * `receive(n)` records n wire bytes from a server binary frame (the server
 * added n to pending_ack). `writeCompleted(n)` records that xterm's
 * `write(data, cb)` callback fired for n bytes (the parser consumed them).
 * `collectAck()` coalesces every completed-but-unacked chunk into ONE ack
 * frame whose bytes are clamped to the outstanding credit, so the client can
 * never send 0, a negative, or an over-ack (all of which make the server
 * close 1008). Debit happens exactly once per collected frame.
 *
 * A fresh tracker (or `reset()`) is required per WebSocket session because
 * the server's pending_ack starts at zero on every upgrade.
 */
export class AckCreditTracker {
  private credit = 0;
  private ackable = 0;
  private receivedTotal = 0;
  private ackedTotal = 0;
  private framesSent = 0;

  /** A server binary frame of `bytes` arrived. */
  receive(bytes: number): void {
    if (!isPositiveInteger(bytes)) return;
    this.credit += bytes;
    this.receivedTotal += bytes;
  }

  /** xterm's write callback reported completion for `bytes`. */
  writeCompleted(bytes: number): void {
    if (!isPositiveInteger(bytes)) return;
    this.ackable += bytes;
  }

  /**
   * Return the coalesced ack frame to flush now, or null when there is
   * nothing safe to acknowledge. The returned frame is already debited from
   * both counters; callers must send it exactly once.
   */
  collectAck(): { type: "ack"; bytes: number } | null {
    if (this.ackable <= 0 || this.credit <= 0) return null;
    const bytes = Math.min(this.ackable, this.credit);
    if (!isPositiveInteger(bytes)) return null;
    this.ackable -= bytes;
    this.credit -= bytes;
    this.ackedTotal += bytes;
    this.framesSent += 1;
    return buildAckFrame(bytes);
  }

  /** Outstanding server-side credit not yet covered by a sent ack. */
  get outstandingCredit(): number {
    return this.credit;
  }

  /** Write-completed bytes waiting to be coalesced into an ack. */
  get coalescedBytes(): number {
    return this.ackable;
  }

  get totals(): { received: number; acked: number; framesSent: number } {
    return { received: this.receivedTotal, acked: this.ackedTotal, framesSent: this.framesSent };
  }

  reset(): void {
    this.credit = 0;
    this.ackable = 0;
    this.receivedTotal = 0;
    this.ackedTotal = 0;
    this.framesSent = 0;
  }
}

// ---------------------------------------------------------------------------
// Ordered terminal writer (FIFO data + resize tasks)
// ---------------------------------------------------------------------------

/**
 * Serializes `Terminal.write` chunks and `Terminal.resize` calls for one
 * xterm session in WIRE ORDER.
 *
 * xterm's `write(data, cb)` callback fires when the parser consumed the chunk;
 * a `size` frame can arrive while a binary chunk is still being parsed, and
 * the resize must be applied AFTER the preceding output is consumed (the
 * server frames are ordered: output then size). Chaining every task on one
 * tail promise guarantees write(A) → resize → write(B) call order even when
 * write callbacks are delayed. `dispose()` drops the queue; the adapter's
 * completion callback additionally guards session identity so a disposed
 * session never touches a live tracker/ack.
 */
export class OrderedTerminalWriter {
  private tail: Promise<void> = Promise.resolve();
  private disposed = false;
  private queuedCount = 0;

  /** Number of data/resize tasks not yet settled (test/diagnostic hook). */
  get pending(): number {
    return this.queuedCount;
  }

  private enqueue(task: () => void | Promise<void>): void {
    if (this.disposed) return;
    this.queuedCount += 1;
    this.tail = this.tail
      .then(() => {
        if (this.disposed) return;
        return task();
      })
      .catch(() => {
        // A failing write/resize must never poison the FIFO chain; the data
        // task itself converts a synchronous write throw into completion.
      })
      .then(() => {
        this.queuedCount -= 1;
      });
  }

  /** Enqueue one raw PTY chunk; `onDone` runs exactly once after xterm's
   * write callback (or a synchronous throw / disposal). */
  enqueueData(
    data: Uint8Array,
    write: (data: Uint8Array, callback: () => void) => void,
    onDone?: () => void,
  ): void {
    this.enqueue(
      () =>
        new Promise<void>((resolve) => {
          if (this.disposed) {
            resolve();
            return;
          }
          let settled = false;
          const finish = (): void => {
            if (settled) return;
            settled = true;
            onDone?.();
            resolve();
          };
          try {
            write(data, finish);
          } catch {
            finish();
          }
        }),
    );
  }

  /** Enqueue a grid resize after all preceding queued output. */
  enqueueSize(cols: number, rows: number, resize: (cols: number, rows: number) => void): void {
    this.enqueue(() => {
      if (this.disposed) return;
      try {
        resize(cols, rows);
      } catch {
        // Terminal disposed mid-queue; the resize is moot.
      }
    });
  }

  /** Drop all pending work. In-flight xterm callbacks may still fire; the
   * adapter guards their effects by session identity. */
  dispose(): void {
    this.disposed = true;
    this.tail = Promise.resolve();
  }
}

// ---------------------------------------------------------------------------
// Scoped effective attach state
// ---------------------------------------------------------------------------

export interface AttachScopeInput {
  /** Address the mounted viewport's controller is bound to (scope key). */
  scopeAddress: string;
  /** Address selected in the console (drives route + snapshot poll). */
  selectedAddress: string | null;
  /** Responsive visibility gate: desktop wide viewport, or mobile detail open. */
  observeVisible: boolean;
  /** Latest controller state for the scoped viewport. */
  state: AttachConnectionState;
}

/**
 * Derive the EFFECTIVE attach state the panel renders and reports upward.
 * The controller state belongs to a scoped viewport keyed by
 * `${scopeAddress}:${generation}`. While the scope does not match the
 * selection or the pane is hidden (mobile list with no detail), the live layer
 * is not mounted and the effective state is the idle sentinel. This single
 * derivation drives both the compact notice strip and the parent's poll
 * cadence/live callback, so the 5000 ms live poll runs only while a live
 * viewport is actually on screen.
 */
export function effectiveAttachState(input: AttachScopeInput): AttachConnectionState {
  const open =
    input.scopeAddress === input.selectedAddress &&
    input.observeVisible;
  return open ? input.state : IDLE_ATTACH_STATE;
}

// ---------------------------------------------------------------------------
// Classification tables
// ---------------------------------------------------------------------------

export interface AttachClassification {
  reason: AttachReason;
  /** Manual Retry is offered in the fallback state. */
  canRetry: boolean;
  /** The controller schedules a bounded automatic reconnect. */
  autoReconnect: boolean;
  /** Surface the global 401 auth gate (agentRuntimeApi onUnauthorized). */
  unauthorized?: boolean;
}

const CLOSE_CLASSIFICATIONS: Readonly<Record<number, AttachClassification>> = {
  // Graceful terminal/process exit: the snapshot underlay is refreshed and
  // the user can manually reopen; no automatic reconnect (the terminal is
  // gone, not the network).
  1000: { reason: "terminal_exited", canRetry: true, autoReconnect: false },
  // Endpoint going away (page/server shutdown): transient.
  1001: { reason: "going_away", canRetry: true, autoReconnect: true },
  // Protocol violations are deterministic for the session shape: manual.
  1002: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  1007: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  // Policy close (bad ack / binary frame / ticket policy): manual.
  1008: { reason: "policy_closed", canRetry: true, autoReconnect: false },
  1009: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  // Server-side transient conditions the coordinator brief lists for the
  // bounded auto-reconnect budget.
  1011: { reason: "internal_error", canRetry: true, autoReconnect: true },
  1012: { reason: "drain", canRetry: true, autoReconnect: true },
  1013: { reason: "service_restart", canRetry: true, autoReconnect: true },
  1014: { reason: "bad_gateway", canRetry: true, autoReconnect: true },
};

/** Classify a WebSocket close code. A missing/unknown code (1005/1006/1015
 * or a raw network drop) is treated as a transient abnormal closure. */
export function classifyCloseCode(code: number | null | undefined): AttachClassification {
  if (typeof code === "number" && Number.isInteger(code)) {
    const known = CLOSE_CLASSIFICATIONS[code];
    if (known) return known;
  }
  return { reason: "abnormal_closure", canRetry: true, autoReconnect: true };
}

/** Classify the attach-ticket HTTP response status. */
export function classifyTicketStatus(status: number): AttachClassification {
  switch (status) {
    case 401:
      return { reason: "ticket_unauthorized", canRetry: false, autoReconnect: false, unauthorized: true };
    case 403:
      return { reason: "ticket_forbidden", canRetry: false, autoReconnect: false };
    case 404:
      return { reason: "ticket_not_found", canRetry: true, autoReconnect: false };
    case 429:
      return { reason: "ticket_rate_limited", canRetry: true, autoReconnect: true };
    case 503:
      return { reason: "ticket_unavailable", canRetry: true, autoReconnect: true };
    case 500:
      return { reason: "ticket_server_error", canRetry: true, autoReconnect: true };
    default:
      if (status >= 500 && status <= 599) {
        return { reason: "ticket_server_error", canRetry: true, autoReconnect: true };
      }
      if (status >= 400 && status <= 499) {
        return { reason: "ticket_bad_request", canRetry: false, autoReconnect: false };
      }
      // 2xx/3xx reaching the classifier is unexpected; treat as transient.
      return { reason: "network_error", canRetry: true, autoReconnect: true };
  }
}

/** Error thrown by the ticket port for a non-OK HTTP response. */
export class AttachTicketHttpError extends Error {
  readonly status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "AttachTicketHttpError";
    this.status = status;
  }
}

/** Classify a ticket-mint rejection: HTTP errors carry a status; anything
 * else (fetch TypeError, abort handled separately by the controller) is a
 * network failure. */
export function classifyTicketError(error: unknown): AttachClassification {
  if (error instanceof AttachTicketHttpError) {
    return classifyTicketStatus(error.status);
  }
  return { reason: "network_error", canRetry: true, autoReconnect: true };
}

/** Exponential backoff with full jitter-ish additive jitter:
 * `min(cap, base * 2^(failedAttempt-1)) + floor(random * jitterMax)`.
 * `failedAttempt` is the number of attempts already started (>=1). */
export function reconnectDelayMs(
  failedAttempt: number,
  random: () => number = Math.random,
): number {
  const n = Number.isInteger(failedAttempt) && failedAttempt > 0 ? failedAttempt : 1;
  const exponential = ATTACH_BACKOFF_BASE_MS * 2 ** (n - 1);
  const base = Math.min(ATTACH_BACKOFF_CAP_MS, exponential);
  const jitter = Math.max(0, Math.floor(random() * ATTACH_JITTER_MAX_MS));
  return base + jitter;
}

// ---------------------------------------------------------------------------
// Injectable controller
// ---------------------------------------------------------------------------

/** Minimal structural WebSocket shape the controller drives. The browser's
 * `WebSocket` satisfies it; tests supply a fake. */
export interface AttachWebSocketLike {
  protocol: string;
  readyState: number;
  binaryType?: string;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  onopen: ((event?: unknown) => void) | null;
  onmessage: ((event: { data: unknown }) => void) | null;
  onclose: ((event: { code: number; reason?: string }) => void) | null;
  onerror: ((event?: unknown) => void) | null;
}

/**
 * Socket-bound context delivered with every binary frame. The `ack` closure
 * is bound to the EXACT WebSocket instance that received the bytes. After a
 * 1012 drain reconnect replaces the controller's current socket, a stale
 * session's context reports `isActive() === false` and its ack is dropped
 * instead of being written onto the new socket — which would corrupt the new
 * session's server-side pending_ack credit (and could trigger a 1008).
 */
export interface AttachBinaryContext {
  readonly connId: number;
  /** True while this exact socket is still the controller's current open
   * socket in the current generation and the controller is not destroyed. */
  isActive(): boolean;
  /** Send an ack frame on this context's own socket; false when stale,
   * closed, or the byte count is invalid. */
  ack(bytes: number): boolean;
}

export const WS_READY_STATE_OPEN = 1;

export type AttachTimerHandle = number;

/** Options for {@link AgentAttachController.start}. The mode is the requested
 * ticket mode; the grid is the viewport's initial full-viewport hint. */
export interface AttachStartOptions {
  mode?: AttachMode;
  cols?: number;
  rows?: number;
}

export interface AgentAttachPorts {
  /** Page location used to derive ws/wss + host. */
  location: AttachLocation;
  /** Mint a fresh one-shot ticket for the requested mode. Respects the
   * per-epoch AbortSignal. The HTTP adapter POSTs `{"mode"}` for interactive
   * and an empty body for observe (back-compat). */
  mintTicket: (
    address: string,
    signal: AbortSignal,
    mode: AttachMode,
  ) => Promise<AttachTicketResponse>;
  /** Construct the transport socket (browser: `new WebSocket(url, protos)`). */
  createWebSocket: (url: string, protocols: readonly string[]) => AttachWebSocketLike;
  /** Schedulers (browser: window.setTimeout/clearTimeout). */
  setTimer: (fn: () => void, delayMs: number) => AttachTimerHandle;
  clearTimer: (handle: AttachTimerHandle) => void;
  /** Maximum ms to wait for ticket mint + WS ready before aborting and retrying. */
  connectTimeoutMs?: number;
  /** Injectable RNG for deterministic jitter in tests. */
  random?: () => number;
  /** Document hidden probe (defaults to false). */
  isDocumentHidden?: () => boolean;
  /** Subscribe to visibility changes; returns an unsubscribe function. */
  onVisibilityChange?: (handler: () => void) => () => void;
  /** State ADT updates (always emitted on transitions). */
  onState?: (state: AttachConnectionState) => void;
  /** Validated ready frame (grid + address). */
  onReady?: (message: AttachReadyMessage) => void;
  /** Validated size frame. */
  onSize?: (message: AttachSizeMessage) => void;
  /** Raw server binary PTY bytes, bound to the receiving socket's context
   *  so the adapter can ack on the exact connection (stale reconnect
   *  sessions must not ack the new socket). */
  onBinary?: (bytes: ArrayBuffer, ctx: AttachBinaryContext) => void;
  /** HTTP 401 on the ticket endpoint: drive the global auth gate. */
  onUnauthorized?: () => void;
  /** Terminal-exited close (1000): refresh the snapshot underlay. */
  onTerminalExited?: () => void;
}

function isAbortError(error: unknown): boolean {
  return (
    typeof error === "object" &&
    error !== null &&
    (error as { name?: unknown }).name === "AbortError"
  );
}

function errorDetail(error: unknown): string {
  if (error instanceof Error) return error.message;
  if (typeof error === "string") return error;
  try {
    return JSON.stringify(error);
  } catch {
    return String(error);
  }
}

/**
 * Epoch-cancelled observe session controller.
 *
 * One instance serves one mounted viewport; `start(address)` may be called
 * again on address change (or `retry()` for a manual reopen). Every start
 * bumps the generation: in-flight ticket fetches are aborted, the old socket
 * is detached and closed with 1000, and late events from the stale epoch are
 * ignored. `stop()` (viewport unmount / Snapshot mode) tears everything down.
 */
export class AgentAttachController {
  private readonly ports: AgentAttachPorts;
  private readonly unsubscribeVisibility: (() => void) | null;

  private generation = 0;
  private address: string | null = null;
  private ws: AttachWebSocketLike | null = null;
  /** Monotonic per-controller connection id; each created socket gets a
   * unique `AttachBinaryContext.connId`. */
  private connSeq = 0;
  private timer: AttachTimerHandle | null = null;
  private abort: AbortController | null = null;
  private attemptsStarted = 0;
  private pausedHidden = false;
  private destroyed = false;
  private state: AttachConnectionState = IDLE_ATTACH_STATE;
  /** Mode requested for the current generation (sent on the ticket POST). */
  private requestedMode: AttachMode = ATTACH_MODE_OBSERVE;
  /** Mode confirmed by the minted ticket / ready frame; gates sendInput. */
  private liveMode: AttachMode = ATTACH_MODE_OBSERVE;
  /** Last known grid hint, reused for reconnect WS URLs. */
  private gridCols = 80;
  private gridRows = 24;

  constructor(ports: AgentAttachPorts) {
    this.ports = ports;
    this.unsubscribeVisibility =
      ports.onVisibilityChange?.(() => this.handleVisibilityChange()) ?? null;
  }

  getState(): AttachConnectionState {
    return this.state;
  }

  /** Start (or restart) the attach session for `address` with a fresh
   * attempt budget and a fresh ticket. `options.mode` selects the ticket
   * mode (observe by default); `options.cols/rows` seed the WS grid query. */
  start(address: string, options: AttachStartOptions = {}): void {
    if (this.destroyed) return;
    if (!validateTerminalAddress(address)) {
      this.emit({
        kind: "fallback",
        reason: "ticket_bad_request",
        canRetry: false,
        attempt: 0,
        maxAttempts: ATTACH_MAX_ATTEMPTS,
        detail: `invalid address ${JSON.stringify(address)}`,
      });
      return;
    }
    this.address = address;
    this.requestedMode = isAttachMode(options.mode) ? options.mode : ATTACH_MODE_OBSERVE;
    const grid = clampAttachGrid(options.cols ?? 80, options.rows ?? 24);
    this.gridCols = grid.cols;
    this.gridRows = grid.rows;
    // Optimistic until the ticket/ready confirms; the minted ticket mode is
    // authoritative and is applied in connect() before the socket opens.
    this.liveMode = this.requestedMode;
    const epoch = this.bumpGeneration();
    this.clearScheduledTimer();
    this.abortTicket();
    this.closeCurrentSocket();
    this.attemptsStarted = 0;
    this.pausedHidden = false;
    void this.connect(epoch);
  }

  /** Manual Retry: fresh budget, fresh ticket, same address/mode/grid. */
  retry(): void {
    if (this.destroyed || this.address === null) return;
    this.start(this.address, {
      mode: this.requestedMode,
      cols: this.gridCols,
      rows: this.gridRows,
    });
  }

  /** The mode confirmed for the current live session (observe until the
   * ticket/ready frame arrives). */
  getMode(): AttachMode {
    return this.liveMode;
  }

  /** Update the grid hint used by automatic reconnect URLs. The viewport's
   * debounced ResizeObserver also calls {@link sendResize} for live PTY
   * resizing; this only remembers the latest geometry for a fresh socket. */
  setGrid(cols: number, rows: number): void {
    const grid = clampAttachGrid(cols, rows);
    this.gridCols = grid.cols;
    this.gridRows = grid.rows;
  }

  /** Send native stdin (keystrokes, paste, IME, control chords) on the
   * current socket. Returns false unless the session is interactive and the
   * socket is open; invalid/oversized payloads are rejected before send. */
  sendInput(data: string): boolean {
    const ws = this.ws;
    if (!ws || ws.readyState !== WS_READY_STATE_OPEN) return false;
    if (this.liveMode !== ATTACH_MODE_INTERACTIVE) return false;
    let frame: { type: "input"; data: string };
    try {
      frame = buildInputFrame(data);
    } catch {
      return false;
    }
    try {
      ws.send(JSON.stringify(frame));
      return true;
    } catch {
      return false;
    }
  }

  /** Send a grid resize on the current interactive socket. Returns false
   * unless interactive + open and the dimensions are within protocol bounds. */
  sendResize(cols: number, rows: number): boolean {
    const ws = this.ws;
    if (!ws || ws.readyState !== WS_READY_STATE_OPEN) return false;
    if (this.liveMode !== ATTACH_MODE_INTERACTIVE) return false;
    let frame: { type: "resize"; cols: number; rows: number };
    try {
      frame = buildResizeFrame(cols, rows);
    } catch {
      return false;
    }
    try {
      ws.send(JSON.stringify(frame));
      this.gridCols = frame.cols;
      this.gridRows = frame.rows;
      return true;
    } catch {
      return false;
    }
  }

  /** Tear down the controller and close the socket with normal code 1000. */
  stop(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    const epoch = this.bumpGeneration();
    this.clearScheduledTimer();
    this.abortTicket();
    this.closeCurrentSocket("viewport unmount");
    this.unsubscribeVisibility?.();
    this.emit({ ...IDLE_ATTACH_STATE, reason: "canceled", canRetry: false }, epoch);
  }

  /** Send the only permitted client frame on a SPECIFIC socket instance.
   * Returns false when that socket is no longer the controller's current
   * open socket or the frame is invalid; the caller's tracker must not debit
   * unless the frame was handed to the socket. */
  private sendAckOn(ws: AttachWebSocketLike, bytes: number): boolean {
    if (this.ws !== ws || ws.readyState !== WS_READY_STATE_OPEN) return false;
    if (!isPositiveInteger(bytes)) return false;
    try {
      ws.send(JSON.stringify(buildAckFrame(bytes)));
      return true;
    } catch {
      return false;
    }
  }

  /** Send the only permitted client frame on the current socket. */
  sendAck(bytes: number): boolean {
    const ws = this.ws;
    if (!ws) return false;
    return this.sendAckOn(ws, bytes);
  }

  // -- internals -----------------------------------------------------------

  private bumpGeneration(): number {
    this.generation += 1;
    return this.generation;
  }

  private emit(state: AttachConnectionState, epoch?: number): void {
    if (epoch !== undefined && epoch !== this.generation) return;
    this.state = state;
    this.ports.onState?.(state);
  }

  private emitState(
    kind: AttachStateKind,
    reason: AttachReason,
    canRetry: boolean,
    extra: Partial<AttachConnectionState> = {},
  ): void {
    this.emit({
      kind,
      reason,
      canRetry,
      attempt: this.attemptsStarted,
      maxAttempts: ATTACH_MAX_ATTEMPTS,
      ...extra,
    });
  }

  private emitFallback(
    epoch: number,
    classification: AttachClassification,
    detail?: string,
  ): void {
    if (epoch !== this.generation || this.destroyed) return;
    this.emit(
      {
        kind: "fallback",
        reason: classification.reason,
        canRetry: classification.canRetry,
        attempt: this.attemptsStarted,
        maxAttempts: ATTACH_MAX_ATTEMPTS,
        detail,
      },
      epoch,
    );
  }

  private clearScheduledTimer(): void {
    if (this.timer !== null) {
      try {
        this.ports.clearTimer(this.timer);
      } catch {
        // Timer already fired / port teardown race; nothing to do.
      }
      this.timer = null;
    }
  }

  private abortTicket(): void {
    if (this.abort !== null) {
      try {
        this.abort.abort();
      } catch {
        // AbortController already settled.
      }
      this.abort = null;
    }
  }

  private detachAndClose(ws: AttachWebSocketLike, code: number = ATTACH_CLOSE_NORMAL, reason?: string): void {
    // Detach handlers first so the close echo / late events cannot re-enter
    // the state machine under a stale epoch.
    ws.onopen = null;
    ws.onmessage = null;
    ws.onclose = null;
    ws.onerror = null;
    try {
      ws.close(code, reason);
    } catch {
      // Fake/broken socket; the epoch cancellation is what matters.
    }
  }

  private closeCurrentSocket(reason = "viewport switch"): void {
    const ws = this.ws;
    this.ws = null;
    if (ws) this.detachAndClose(ws, ATTACH_CLOSE_NORMAL, reason);
  }

  private isDocumentHidden(): boolean {
    try {
      return this.ports.isDocumentHidden?.() ?? false;
    } catch {
      return false;
    }
  }

  private handleVisibilityChange(): void {
    if (this.destroyed) return;
    if (!this.isDocumentHidden() && this.pausedHidden) {
      this.pausedHidden = false;
      const epoch = this.generation;
      this.clearScheduledTimer();
      void this.connect(epoch);
    }
  }

  private async connect(epoch: number): Promise<void> {
    if (this.destroyed || epoch !== this.generation || this.address === null) return;
    this.clearScheduledTimer();
    this.attemptsStarted += 1;
    const attempt = this.attemptsStarted;
    this.emitState("connecting", "connecting", false, { attempt });

    const connectTimeoutMs = this.ports.connectTimeoutMs ?? ATTACH_CONNECT_TIMEOUT_MS;
    if (connectTimeoutMs > 0) {
      this.timer = this.ports.setTimer(() => {
        this.timer = null;
        if (this.destroyed || epoch !== this.generation) return;
        this.abortTicket();
        this.closeCurrentSocket("connect timeout");
        this.handleFailure(
          epoch,
          { reason: "network_error", canRetry: true, autoReconnect: true },
          "connect timeout",
        );
      }, connectTimeoutMs);
    }

    const abort = new AbortController();
    this.abort = abort;

    let ticket: AttachTicketResponse;
    try {
      ticket = await this.ports.mintTicket(this.address, abort.signal, this.requestedMode);
    } catch (error) {
      if (epoch !== this.generation) return;
      if (abort.signal.aborted || isAbortError(error)) return;
      this.abort = null;
      this.handleFailure(epoch, classifyTicketError(error), `ticket mint failed: ${errorDetail(error)}`);
      return;
    }
    if (epoch !== this.generation || abort.signal.aborted || this.destroyed) return;
    this.abort = null;

    const parsedTicket = parseAttachTicketResponse(ticket);
    if (parsedTicket === null) {
      this.handleFailure(
        epoch,
        { reason: "protocol_error", canRetry: true, autoReconnect: true },
        "attach-ticket response failed strict validation",
      );
      return;
    }
    // The server's minted mode is authoritative (e.g. a downgrade for a
    // read-only principal); input gating follows it.
    this.liveMode = parsedTicket.mode;

    // The initial grid hint matters only for interactive sessions: the PTY
    // opens at the viewport's computed full-grid size before the first
    // resize frame. Observe sessions keep the historical bare attach URL
    // (the server ignores the hint for read-only streams). The minted ticket
    // mode is authoritative here (a downgrade drops the query too).
    const gridHint =
      parsedTicket.mode === ATTACH_MODE_INTERACTIVE
        ? { cols: this.gridCols, rows: this.gridRows }
        : undefined;
    const url = attachWebSocketUrl(this.ports.location, this.address, gridHint);
    const protocols = attachSubprotocols(parsedTicket.ticket);

    let ws: AttachWebSocketLike;
    try {
      ws = this.ports.createWebSocket(url, protocols);
    } catch (error) {
      if (epoch !== this.generation) return;
      this.handleFailure(
        epoch,
        { reason: "network_error", canRetry: true, autoReconnect: true },
        `WebSocket construction failed: ${errorDetail(error)}`,
      );
      return;
    }

    this.ws = ws;
    const connId = (this.connSeq += 1);
    // Bound every binary frame's ack path to THIS socket instance. The
    // closure captures `ws`; after reconnect `this.ws` points elsewhere and
    // `isActive()` goes false for the stale context.
    const binaryCtx: AttachBinaryContext = {
      connId,
      isActive: () => !this.destroyed && this.ws === ws && epoch === this.generation,
      ack: (bytes: number) => this.sendAckOn(ws, bytes),
    };
    if ("binaryType" in ws) {
      try {
        ws.binaryType = "arraybuffer";
      } catch {
        // Some fakes reject assignment; message normalization handles views.
      }
    }
    ws.onopen = () => this.handleOpen(epoch, ws);
    ws.onmessage = (event) => this.handleMessage(epoch, event?.data, binaryCtx);
    ws.onerror = () => {
      // The subsequent close event carries the classified code; nothing to
      // do here (browsers fire error before close).
    };
    ws.onclose = (event) => this.handleClose(epoch, ws, event?.code, event?.reason);
  }

  private handleOpen(epoch: number, ws: AttachWebSocketLike): void {
    if (epoch !== this.generation) {
      this.detachAndClose(ws, ATTACH_CLOSE_NORMAL, "stale epoch open");
      return;
    }
    // The server must echo exactly spawn-terminal.v1. A missing/different
    // protocol means the ticket/subprotocol handshake did not bind. The
    // client-side close uses 1000 (not 1008): the WHATWG WebSocket.close()
    // grammar only permits undefined/1000/3000-4999, so a browser would
    // throw InvalidAccessError on 1008 and never actually close the socket.
    // The state machine still classifies the mismatch as a manual protocol
    // error via handleFailure below.
    if (ws.protocol !== ATTACH_WS_PROTOCOL) {
      const detail = `negotiated protocol ${ws.protocol === "" ? "(none)" : JSON.stringify(ws.protocol)}`;
      if (this.ws === ws) this.ws = null;
      this.detachAndClose(ws, ATTACH_CLOSE_NORMAL, "unexpected subprotocol");
      this.handleFailure(
        epoch,
        { reason: "protocol_error", canRetry: true, autoReconnect: false },
        detail,
      );
    }
  }

  private handleMessage(
    epoch: number,
    data: unknown,
    ctx: AttachBinaryContext,
  ): void {
    if (epoch !== this.generation || this.destroyed) return;

    if (typeof data === "string") {
      const message = parseAttachTextMessage(data);
      if (message === null) return; // malformed/unknown text: ignore
      this.clearScheduledTimer();
      if (message.type === "ready") {
        // A confirmed session resets the reconnect budget.
        this.attemptsStarted = 0;
        this.pausedHidden = false;
        this.liveMode = message.mode;
        this.gridCols = message.cols;
        this.gridRows = message.rows;
        this.emitState("live", "ready", false, {
          attempt: 0,
          cols: message.cols,
          rows: message.rows,
          mode: message.mode,
        });
        this.ports.onReady?.(message);
      } else {
        this.emitState("live", "ready", false, {
          attempt: 0,
          cols: message.cols,
          rows: message.rows,
          mode: this.liveMode,
        });
        this.ports.onSize?.(message);
      }
      return;
    }

    const bytes = normalizeBinary(data);
    if (bytes !== null) {
      this.ports.onBinary?.(bytes, ctx);
    }
  }

  private handleClose(
    epoch: number,
    ws: AttachWebSocketLike,
    code: number | undefined,
    reason: string | undefined,
  ): void {
    if (epoch !== this.generation) return;
    if (this.ws === ws) this.ws = null;
    const classification = classifyCloseCode(code);
    this.handleFailure(epoch, classification, reason ? `close ${code ?? "?"}: ${reason}` : `close code ${code ?? "missing"}`);
  }

  /** Route a classified failure to auto-reconnect scheduling or fallback. */
  private handleFailure(
    epoch: number,
    classification: AttachClassification,
    detail?: string,
  ): void {
    if (epoch !== this.generation || this.destroyed) return;
    this.clearScheduledTimer();

    if (classification.unauthorized) {
      this.ports.onUnauthorized?.();
    }

    if (!classification.autoReconnect) {
      this.emitFallback(epoch, classification, detail);
      if (classification.reason === "terminal_exited") {
        this.ports.onTerminalExited?.();
      }
      return;
    }

    if (this.attemptsStarted >= ATTACH_MAX_ATTEMPTS) {
      this.emitFallback(
        epoch,
        { reason: "retries_exhausted", canRetry: true, autoReconnect: false },
        `after ${ATTACH_MAX_ATTEMPTS} attempts: ${classification.reason}${detail ? ` (${detail})` : ""}`,
      );
      return;
    }

    this.scheduleReconnect(epoch, classification.reason, detail);
  }

  private scheduleReconnect(
    epoch: number,
    reason: AttachReason,
    detail?: string,
  ): void {
    const failedAttempt = Math.max(1, this.attemptsStarted);
    const delayMs = reconnectDelayMs(failedAttempt, this.ports.random ?? Math.random);
    const hidden = this.isDocumentHidden();
    this.pausedHidden = hidden;
    // `kind:"reconnecting"` carries the phase; `reason` keeps the structured
    // failure cause (drain/network_error/ticket_rate_limited/...) so the UI
    // badge and the E2E hooks can explain the retry.
    this.emitState("reconnecting", reason, true, {
      attempt: this.attemptsStarted + 1,
      delayMs,
      pausedHidden: hidden,
      detail: detail || undefined,
    });

    if (hidden) {
      // The visibility handler resumes with an immediate connect when the
      // document becomes visible again.
      return;
    }

    this.timer = this.ports.setTimer(() => {
      this.timer = null;
      if (epoch !== this.generation || this.destroyed) return;
      if (this.isDocumentHidden()) {
        this.pausedHidden = true;
        this.emit({ ...this.state, pausedHidden: true }, epoch);
        return;
      }
      void this.connect(epoch);
    }, delayMs);
  }
}

/** Normalize WS binary payloads to a fresh ArrayBuffer. The browser adapter
 * sets binaryType="arraybuffer"; this also tolerates Node Buffer / views. */
export function normalizeBinary(data: unknown): ArrayBuffer | null {
  if (data instanceof ArrayBuffer) return data;
  if (ArrayBuffer.isView(data)) {
    const view = data as ArrayBufferView;
    return view.buffer.slice(
      view.byteOffset,
      view.byteOffset + view.byteLength,
    ) as ArrayBuffer;
  }
  return null;
}

/** Machine/host prefix parsed from a terminal address (e.g. `n252/w1` -> `n252`,
 * `mac24:term` -> `mac24`). Local addresses return `null`. */
export function terminalMachine(address: string): string | null {
  const trimmed = address.trim();
  if (!trimmed) return null;
  const slashIdx = trimmed.indexOf("/");
  if (slashIdx > 0) return trimmed.slice(0, slashIdx);
  const colonIdx = trimmed.indexOf(":");
  if (colonIdx > 0) return trimmed.slice(0, colonIdx);
  return null;
}

export interface AttachDiagnostic {
  readonly headline: string;
  readonly hint: string;
  readonly rawDetail: string | null;
}

/** Reduce raw close reasons / attach-ticket messages to closed status/close
 * tokens so sensitive server details never appear in the UI. */
export function sanitizeAttachDetail(
  reason: AttachReason,
  rawDetail?: string | null,
): string | null {
  if (rawDetail) {
    const httpMatch = /\b(?:attach-ticket|HTTP)\s+(\d{3})\b/i.exec(rawDetail);
    if (httpMatch) return `HTTP ${httpMatch[1]}`;
    const closeMatch = /\bclose(?:\s+code)?\s+(\d{4})\b/i.exec(rawDetail);
    if (closeMatch) return `close ${closeMatch[1]}`;
  }
  switch (reason) {
    case "ticket_bad_request":
      return "HTTP 400";
    case "ticket_unauthorized":
      return "HTTP 401";
    case "ticket_forbidden":
      return "HTTP 403";
    case "ticket_not_found":
      return "HTTP 404";
    case "ticket_rate_limited":
      return "HTTP 429";
    case "ticket_unavailable":
      return "HTTP 503";
    case "ticket_server_error":
      return "HTTP 5xx";
    case "bad_gateway":
      return "close 1014";
    case "internal_error":
      return "close 1011";
    case "drain":
    case "service_restart":
      return "close 1012";
    case "policy_closed":
      return "close 1008";
    case "protocol_error":
      return "close 1002";
    case "going_away":
      return "close 1001";
    case "abnormal_closure":
      return "close 1006";
    case "terminal_exited":
      return "close 1000";
    case "retries_exhausted":
      return "reconnect limit";
    case "network_error":
      return "network";
    default:
      return null;
  }
}

/** Human-facing bilingual diagnosis + next step for any attach failure or
 * stalled live stream, including explicit remote-bridge explanations when a
 * cross-node address fails at 503/5xx/1006/retries. */
export function diagnoseAttachFailure(
  state: AttachConnectionState,
  address: string,
  locale: Locale,
): AttachDiagnostic {
  const machine = terminalMachine(address);
  const rawDetail = sanitizeAttachDetail(state.reason, state.detail);
  const bridgeHint = machine
    ? tr(
        locale,
        `目标终端位于远程节点 ${machine}：需要控制面与节点端同时开启终端桥接通道；请确认两者在线且已更新版本，或尝试重试 / 在新标签页打开。`,
        `Target terminal is on remote node ${machine}: both the control plane and node terminal bridge must be connected and upgraded. Verify connectivity, retry, or open in a new tab.`,
      )
    : tr(
        locale,
        "本地控制面/终端代理尚未建立实时流，可点击重试或刷新页面后再试。",
        "The local terminal daemon has not accepted the live stream yet; retry or refresh the page.",
      );

  switch (state.reason) {
    case "terminal_exited":
      return {
        headline: tr(locale, "终端进程已退出，已保留最后画面", "Terminal process exited; snapshot preserved"),
        hint: tr(locale, "终端会话已结束，可在下方查看保留画面与事件记录。", "The session has ended. Review the preserved screen or events below."),
        rawDetail,
      };
    case "ticket_not_found":
      return {
        headline: tr(locale, "终端不存在或已释放（404）", "Terminal not found or released (404)"),
        hint: tr(locale, "可能尚未创建实时入口或刚刚退出；请刷新终端列表后再试。", "The terminal endpoint may not exist or already exited. Refresh the terminal list and retry."),
        rawDetail,
      };
    case "ticket_unauthorized":
      return {
        headline: tr(locale, "登录凭据已失效（401）", "Session unauthorized (401)"),
        hint: tr(locale, "请重新验证访问令牌或刷新页面后再试。", "Re-verify your access token or refresh the page before retrying."),
        rawDetail,
      };
    case "ticket_forbidden":
      return {
        headline: tr(locale, "当前凭据无权接入此终端（403）", "Forbidden to attach to this terminal (403)"),
        hint: tr(locale, "只读或外部受限凭据不能建立终端实时流，请使用有权限的设备令牌。", "Read-only or restricted tokens cannot attach to this terminal. Use an operator device token."),
        rawDetail,
      };
    case "ticket_bad_request":
      return {
        headline: tr(locale, "终端地址无效（400）", "Invalid terminal address (400)"),
        hint: tr(locale, "请检查 URL 中的终端地址格式，并从侧栏重新选择终端。", "Verify the terminal address in the route and reselect from the sidebar."),
        rawDetail,
      };
    case "ticket_rate_limited":
      return {
        headline: tr(locale, "实时连接过于频繁（429）", "Too many attach requests (429)"),
        hint: tr(locale, "服务端正在限流，稍候几秒后会自动或手动重连。", "The server rate-limited attach tickets. Wait a moment and retry."),
        rawDetail,
      };
    case "ticket_unavailable":
      return {
        headline: tr(locale, "终端实时桥接暂不可用（503）", "Live terminal bridge unavailable (503)"),
        hint: bridgeHint,
        rawDetail,
      };
    case "ticket_server_error":
    case "bad_gateway":
    case "internal_error":
      return {
        headline: tr(locale, "实时网关通信异常（502 / 5xx）", "Live attach gateway error (502 / 5xx)"),
        hint: bridgeHint,
        rawDetail,
      };
    case "retries_exhausted":
      return {
        headline: tr(locale, `连续 ${state.maxAttempts} 次自动重连失败`, `Auto-reconnect failed after ${state.maxAttempts} attempts`),
        hint: bridgeHint,
        rawDetail,
      };
    case "network_error":
    case "abnormal_closure":
    case "going_away":
      return {
        headline: tr(locale, "实时 WebSocket 链路中断（1006 / 网络异常）", "Live WebSocket connection dropped (1006 / network)"),
        hint: bridgeHint,
        rawDetail,
      };
    case "drain":
    case "service_restart":
      return {
        headline: tr(locale, "控制面或节点正在重启（1012）", "Control plane or node restarting (1012)"),
        hint: tr(locale, "服务重启期间已保留最新画面，系统恢复后将自动重连。", "Service restart in progress; the latest screen stays visible while auto-reconnect runs."),
        rawDetail,
      };
    case "policy_closed":
    case "protocol_error":
      return {
        headline: tr(locale, "实时协议或策略校验未通过（1008 / 1002）", "Protocol or policy rejection (1008 / 1002)"),
        hint: tr(locale, "控制面与节点端或浏览器协议版本可能不一致，请刷新页面或重试。", "Control plane, node bridge, or browser protocol version may mismatch. Reload the page or retry."),
        rawDetail,
      };
    case "idle":
    case "connecting":
    case "ready":
    case "canceled":
      return {
        headline: tr(locale, "实时屏幕暂未连接", "Live screen not connected"),
        hint: bridgeHint,
        rawDetail,
      };
  }
}
