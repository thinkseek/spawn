// Pure observe/interactive attach session core: ticket/URL helpers, strict frame parsers,
// AckCreditTracker, OrderedTerminalWriter, close/HTTP classifiers, and AgentAttachController.
import { validateTerminalAddress } from "./agentRuntime.ts";
import { tr, type Locale } from "./i18n.ts";

export const ATTACH_WS_PROTOCOL = "spawn-terminal.v1";
export const ATTACH_TICKET_PROTOCOL_PREFIX = "spawn-attach-ticket-";
export const ATTACH_TICKET_KIND_PROTOCOL = "spawn-attach-ticket";

export type AttachMode = "observe" | "interactive";
export const ATTACH_MODE_OBSERVE: AttachMode = "observe";
export const ATTACH_MODE_INTERACTIVE: AttachMode = "interactive";

export const ATTACH_INPUT_MAX_UTF8_BYTES = 64 * 1024;
export const ATTACH_RESIZE_COLS_MIN = 2;
export const ATTACH_RESIZE_COLS_MAX = 500;
export const ATTACH_RESIZE_ROWS_MIN = 2;
export const ATTACH_RESIZE_ROWS_MAX = 200;

export const ATTACH_MAX_ATTEMPTS = 6;
export const ATTACH_BACKOFF_BASE_MS = 250;
export const ATTACH_BACKOFF_CAP_MS = 8_000;
export const ATTACH_JITTER_MAX_MS = 250;
export const ATTACH_CONNECT_TIMEOUT_MS = 12_000;
export const ATTACH_CLOSE_NORMAL = 1000;
export const ATTACH_ACK_FRAME_TYPE = "ack" as const;
export const WS_READY_STATE_OPEN = 1;

const utf8Encoder = new TextEncoder();
const ATTACH_TICKET_TOKEN_RE = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;

export const utf8ByteLength = (text: string): number => utf8Encoder.encode(text).byteLength;
export const isAttachMode = (v: unknown): v is AttachMode =>
  v === ATTACH_MODE_OBSERVE || v === ATTACH_MODE_INTERACTIVE;
export const isPositiveInteger = (v: unknown): v is number =>
  typeof v === "number" && Number.isInteger(v) && v > 0;
const isRecord = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

export type AttachStateKind = "idle" | "connecting" | "live" | "reconnecting" | "fallback";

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
  canRetry: boolean;
  attempt: number;
  maxAttempts: number;
  delayMs?: number;
  pausedHidden?: boolean;
  cols?: number;
  rows?: number;
  mode?: AttachMode;
  detail?: string;
}

export const IDLE_ATTACH_STATE: AttachConnectionState = {
  kind: "idle",
  reason: "idle",
  canRetry: false,
  attempt: 0,
  maxAttempts: ATTACH_MAX_ATTEMPTS,
};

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

export function attachTicketPath(address: string): string {
  if (!validateTerminalAddress(address))
    throw new Error(`invalid terminal address for attach ticket: ${JSON.stringify(address)}`);
  return `/api/agents/${encodeURIComponent(address)}/attach-ticket`;
}

export function attachStreamPath(address: string): string {
  if (!validateTerminalAddress(address))
    throw new Error(`invalid terminal address for attach stream: ${JSON.stringify(address)}`);
  return `/api/agents/${encodeURIComponent(address)}/attach`;
}

export function attachWebSocketUrl(
  location: AttachLocation,
  address: string,
  grid?: { cols?: number; rows?: number },
): string {
  const scheme = location.protocol === "https:" || location.protocol === "wss:" ? "wss:" : "ws:";
  let url = `${scheme}//${location.host}${attachStreamPath(address)}`;
  if (isPositiveInteger(grid?.cols) && isPositiveInteger(grid?.rows))
    url += `?cols=${grid.cols}&rows=${grid.rows}`;
  return url;
}

export function attachSubprotocols(ticket: string): readonly [string, string] {
  if (typeof ticket !== "string" || !ticket.length)
    throw new Error("attach ticket must be a non-empty string");
  return [ATTACH_WS_PROTOCOL, `${ATTACH_TICKET_PROTOCOL_PREFIX}${ticket}`];
}

export function parseAttachTicketResponse(raw: unknown): AttachTicketResponse | null {
  if (!isRecord(raw)) return null;
  const { ticket, subprotocol, protocol, mode, expires_in_secs } = raw;
  if (
    typeof ticket !== "string" ||
    !ticket.length ||
    !ATTACH_TICKET_TOKEN_RE.test(ticket) ||
    subprotocol !== ATTACH_WS_PROTOCOL ||
    protocol !== ATTACH_TICKET_KIND_PROTOCOL ||
    !isAttachMode(mode) ||
    !isPositiveInteger(expires_in_secs)
  )
    return null;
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

export function parseReadyMessage(raw: unknown): AttachReadyMessage | null {
  if (!isRecord(raw) || raw.type !== "ready" || !isAttachMode(raw.mode)) return null;
  if (
    typeof raw.address !== "string" ||
    !raw.address.length ||
    !isPositiveInteger(raw.cols) ||
    !isPositiveInteger(raw.rows)
  )
    return null;
  return { type: "ready", mode: raw.mode, address: raw.address, cols: raw.cols, rows: raw.rows };
}

export function parseSizeMessage(raw: unknown): AttachSizeMessage | null {
  if (
    !isRecord(raw) ||
    raw.type !== "size" ||
    !isPositiveInteger(raw.cols) ||
    !isPositiveInteger(raw.rows)
  )
    return null;
  return { type: "size", cols: raw.cols, rows: raw.rows };
}

export function parseAttachTextMessage(
  text: string,
): AttachReadyMessage | AttachSizeMessage | null {
  try {
    const parsed: unknown = JSON.parse(text);
    return parseReadyMessage(parsed) ?? parseSizeMessage(parsed);
  } catch {
    return null;
  }
}

export function buildAckFrame(bytes: number): { type: "ack"; bytes: number } {
  if (!isPositiveInteger(bytes))
    throw new Error(`ack bytes must be a positive integer, got ${String(bytes)}`);
  return { type: ATTACH_ACK_FRAME_TYPE, bytes };
}

export function buildInputFrame(data: string): { type: "input"; data: string } {
  if (typeof data !== "string" || !data.length)
    throw new Error("input data must be a non-empty string");
  const bytes = utf8ByteLength(data);
  if (bytes > ATTACH_INPUT_MAX_UTF8_BYTES)
    throw new Error(`input data is ${bytes} UTF-8 bytes; limit is ${ATTACH_INPUT_MAX_UTF8_BYTES}`);
  return { type: "input", data };
}

export function buildResizeFrame(
  cols: number,
  rows: number,
): { type: "resize"; cols: number; rows: number } {
  if (
    !Number.isInteger(cols) ||
    cols < ATTACH_RESIZE_COLS_MIN ||
    cols > ATTACH_RESIZE_COLS_MAX ||
    !Number.isInteger(rows) ||
    rows < ATTACH_RESIZE_ROWS_MIN ||
    rows > ATTACH_RESIZE_ROWS_MAX
  ) {
    throw new Error(
      `resize bounds are cols ${ATTACH_RESIZE_COLS_MIN}..=${ATTACH_RESIZE_COLS_MAX} and rows ${ATTACH_RESIZE_ROWS_MIN}..=${ATTACH_RESIZE_ROWS_MAX}, got ${cols}x${rows}`,
    );
  }
  return { type: "resize", cols, rows };
}

export const clampAttachGrid = (cols: number, rows: number): { cols: number; rows: number } => ({
  cols: Math.min(ATTACH_RESIZE_COLS_MAX, Math.max(ATTACH_RESIZE_COLS_MIN, Math.round(cols))),
  rows: Math.min(ATTACH_RESIZE_ROWS_MAX, Math.max(ATTACH_RESIZE_ROWS_MIN, Math.round(rows))),
});

export class AckCreditTracker {
  private credit = 0;
  private ackable = 0;
  private receivedTotal = 0;
  private ackedTotal = 0;
  private framesSent = 0;

  receive(bytes: number): void {
    if (!isPositiveInteger(bytes)) return;
    this.credit += bytes;
    this.receivedTotal += bytes;
  }

  writeCompleted(bytes: number): void {
    if (!isPositiveInteger(bytes)) return;
    this.ackable += bytes;
  }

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

  get outstandingCredit(): number {
    return this.credit;
  }
  get coalescedBytes(): number {
    return this.ackable;
  }
  get totals(): { received: number; acked: number; framesSent: number } {
    return { received: this.receivedTotal, acked: this.ackedTotal, framesSent: this.framesSent };
  }

  reset(): void {
    this.credit = this.ackable = this.receivedTotal = this.ackedTotal = this.framesSent = 0;
  }
}

export class OrderedTerminalWriter {
  private tail: Promise<void> = Promise.resolve();
  private disposed = false;
  private queuedCount = 0;

  get pending(): number {
    return this.queuedCount;
  }

  private enqueue(task: () => void | Promise<void>): void {
    if (this.disposed) return;
    this.queuedCount += 1;
    this.tail = this.tail
      .then(() => (this.disposed ? undefined : task()))
      .catch(() => undefined)
      .then(() => {
        this.queuedCount -= 1;
      });
  }

  enqueueData(
    data: Uint8Array,
    write: (data: Uint8Array, cb: () => void) => void,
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
          const finish = () => {
            if (!settled) {
              settled = true;
              onDone?.();
              resolve();
            }
          };
          try {
            write(data, finish);
          } catch {
            finish();
          }
        }),
    );
  }

  enqueueSize(cols: number, rows: number, resize: (cols: number, rows: number) => void): void {
    this.enqueue(() => {
      if (!this.disposed)
        try {
          resize(cols, rows);
        } catch {
          /* disposed mid-queue */
        }
    });
  }

  dispose(): void {
    this.disposed = true;
    this.tail = Promise.resolve();
  }
}

export interface AttachScopeInput {
  scopeAddress: string;
  selectedAddress: string | null;
  observeVisible: boolean;
  state: AttachConnectionState;
}

export const effectiveAttachState = (input: AttachScopeInput): AttachConnectionState =>
  input.scopeAddress === input.selectedAddress && input.observeVisible
    ? input.state
    : IDLE_ATTACH_STATE;

export interface AttachClassification {
  reason: AttachReason;
  canRetry: boolean;
  autoReconnect: boolean;
  unauthorized?: boolean;
}

const CLOSE_CLASSIFICATIONS: Readonly<Record<number, AttachClassification>> = {
  1000: { reason: "terminal_exited", canRetry: true, autoReconnect: false },
  1001: { reason: "going_away", canRetry: true, autoReconnect: true },
  1002: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  1007: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  1008: { reason: "policy_closed", canRetry: true, autoReconnect: false },
  1009: { reason: "protocol_error", canRetry: true, autoReconnect: false },
  1011: { reason: "internal_error", canRetry: true, autoReconnect: true },
  1012: { reason: "drain", canRetry: true, autoReconnect: true },
  1013: { reason: "service_restart", canRetry: true, autoReconnect: true },
  1014: { reason: "bad_gateway", canRetry: true, autoReconnect: true },
};

export function classifyCloseCode(code: number | null | undefined): AttachClassification {
  return (
    (typeof code === "number" && Number.isInteger(code) && CLOSE_CLASSIFICATIONS[code]) || {
      reason: "abnormal_closure",
      canRetry: true,
      autoReconnect: true,
    }
  );
}

export function classifyTicketStatus(status: number): AttachClassification {
  if (status === 401)
    return {
      reason: "ticket_unauthorized",
      canRetry: false,
      autoReconnect: false,
      unauthorized: true,
    };
  if (status === 403) return { reason: "ticket_forbidden", canRetry: false, autoReconnect: false };
  if (status === 404) return { reason: "ticket_not_found", canRetry: true, autoReconnect: false };
  if (status === 429) return { reason: "ticket_rate_limited", canRetry: true, autoReconnect: true };
  if (status === 503) return { reason: "ticket_unavailable", canRetry: true, autoReconnect: true };
  if (status >= 500 && status <= 599)
    return { reason: "ticket_server_error", canRetry: true, autoReconnect: true };
  if (status >= 400 && status <= 499)
    return { reason: "ticket_bad_request", canRetry: false, autoReconnect: false };
  return { reason: "network_error", canRetry: true, autoReconnect: true };
}

export class AttachTicketHttpError extends Error {
  readonly status: number;
  constructor(status: number, message: string) {
    super(message);
    this.name = "AttachTicketHttpError";
    this.status = status;
  }
}

export const classifyTicketError = (error: unknown): AttachClassification =>
  error instanceof AttachTicketHttpError
    ? classifyTicketStatus(error.status)
    : { reason: "network_error", canRetry: true, autoReconnect: true };

export function reconnectDelayMs(
  failedAttempt: number,
  random: () => number = Math.random,
): number {
  const n = Number.isInteger(failedAttempt) && failedAttempt > 0 ? failedAttempt : 1;
  return (
    Math.min(ATTACH_BACKOFF_CAP_MS, ATTACH_BACKOFF_BASE_MS * 2 ** (n - 1)) +
    Math.max(0, Math.floor(random() * ATTACH_JITTER_MAX_MS))
  );
}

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

export interface AttachBinaryContext {
  readonly connId: number;
  isActive(): boolean;
  ack(bytes: number): boolean;
}

export type AttachTimerHandle = number;
export interface AttachStartOptions {
  mode?: AttachMode;
  cols?: number;
  rows?: number;
}

export interface AgentAttachPorts {
  location: AttachLocation;
  mintTicket: (
    address: string,
    signal: AbortSignal,
    mode: AttachMode,
  ) => Promise<AttachTicketResponse>;
  createWebSocket: (url: string, protocols: readonly string[]) => AttachWebSocketLike;
  setTimer: (fn: () => void, delayMs: number) => AttachTimerHandle;
  clearTimer: (handle: AttachTimerHandle) => void;
  connectTimeoutMs?: number;
  random?: () => number;
  isDocumentHidden?: () => boolean;
  onVisibilityChange?: (handler: () => void) => () => void;
  onState?: (state: AttachConnectionState) => void;
  onReady?: (message: AttachReadyMessage) => void;
  onSize?: (message: AttachSizeMessage) => void;
  onBinary?: (bytes: ArrayBuffer, ctx: AttachBinaryContext) => void;
  onUnauthorized?: () => void;
  onTerminalExited?: () => void;
}

const isAbortError = (e: unknown): boolean =>
  typeof e === "object" && e !== null && (e as { name?: unknown }).name === "AbortError";
function errorDetail(e: unknown): string {
  if (e instanceof Error) return e.message;
  if (typeof e === "string") return e;
  try {
    return JSON.stringify(e);
  } catch {
    return String(e);
  }
}

export class AgentAttachController {
  private readonly ports: AgentAttachPorts;
  private readonly unsubscribeVisibility: (() => void) | null;
  private generation = 0;
  private address: string | null = null;
  private ws: AttachWebSocketLike | null = null;
  private connSeq = 0;
  private timer: AttachTimerHandle | null = null;
  private abort: AbortController | null = null;
  private attemptsStarted = 0;
  private pausedHidden = false;
  private destroyed = false;
  private state: AttachConnectionState = IDLE_ATTACH_STATE;
  private requestedMode: AttachMode = ATTACH_MODE_OBSERVE;
  private liveMode: AttachMode = ATTACH_MODE_OBSERVE;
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
  getMode(): AttachMode {
    return this.liveMode;
  }

  setGrid(cols: number, rows: number): void {
    const g = clampAttachGrid(cols, rows);
    this.gridCols = g.cols;
    this.gridRows = g.rows;
  }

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
    this.setGrid(options.cols ?? 80, options.rows ?? 24);
    this.liveMode = this.requestedMode;
    const epoch = ++this.generation;
    this.clearScheduledTimer();
    this.abortTicket();
    this.closeCurrentSocket();
    this.attemptsStarted = 0;
    this.pausedHidden = false;
    void this.connect(epoch);
  }

  retry(): void {
    if (!this.destroyed && this.address !== null) {
      this.start(this.address, {
        mode: this.requestedMode,
        cols: this.gridCols,
        rows: this.gridRows,
      });
    }
  }

  sendInput(data: string): boolean {
    if (
      !this.ws ||
      this.ws.readyState !== WS_READY_STATE_OPEN ||
      this.liveMode !== ATTACH_MODE_INTERACTIVE
    )
      return false;
    try {
      this.ws.send(JSON.stringify(buildInputFrame(data)));
      return true;
    } catch {
      return false;
    }
  }

  sendResize(cols: number, rows: number): boolean {
    if (
      !this.ws ||
      this.ws.readyState !== WS_READY_STATE_OPEN ||
      this.liveMode !== ATTACH_MODE_INTERACTIVE
    )
      return false;
    try {
      const frame = buildResizeFrame(cols, rows);
      this.ws.send(JSON.stringify(frame));
      this.gridCols = frame.cols;
      this.gridRows = frame.rows;
      return true;
    } catch {
      return false;
    }
  }

  stop(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    const epoch = ++this.generation;
    this.clearScheduledTimer();
    this.abortTicket();
    this.closeCurrentSocket("viewport unmount");
    this.unsubscribeVisibility?.();
    this.emit({ ...IDLE_ATTACH_STATE, reason: "canceled", canRetry: false }, epoch);
  }

  private sendAckOn(ws: AttachWebSocketLike, bytes: number): boolean {
    if (this.ws !== ws || ws.readyState !== WS_READY_STATE_OPEN || !isPositiveInteger(bytes))
      return false;
    try {
      ws.send(JSON.stringify(buildAckFrame(bytes)));
      return true;
    } catch {
      return false;
    }
  }

  sendAck(bytes: number): boolean {
    return this.ws ? this.sendAckOn(this.ws, bytes) : false;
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

  private emitFallback(epoch: number, c: AttachClassification, detail?: string): void {
    if (epoch !== this.generation || this.destroyed) return;
    this.emit(
      {
        kind: "fallback",
        reason: c.reason,
        canRetry: c.canRetry,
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
        /* noop */
      }
      this.timer = null;
    }
  }

  private abortTicket(): void {
    if (this.abort !== null) {
      try {
        this.abort.abort();
      } catch {
        /* noop */
      }
      this.abort = null;
    }
  }

  private detachAndClose(
    ws: AttachWebSocketLike,
    code: number = ATTACH_CLOSE_NORMAL,
    reason?: string,
  ): void {
    ws.onopen = ws.onmessage = ws.onclose = ws.onerror = null;
    try {
      ws.close(code, reason);
    } catch {
      /* noop */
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
    if (this.destroyed || this.isDocumentHidden() || !this.pausedHidden) return;
    this.pausedHidden = false;
    this.clearScheduledTimer();
    void this.connect(this.generation);
  }

  private async connect(epoch: number): Promise<void> {
    if (this.destroyed || epoch !== this.generation || this.address === null) return;
    this.clearScheduledTimer();
    const attempt = ++this.attemptsStarted;
    this.emitState("connecting", "connecting", false, { attempt });

    const timeout = this.ports.connectTimeoutMs ?? ATTACH_CONNECT_TIMEOUT_MS;
    if (timeout > 0) {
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
      }, timeout);
    }

    const abort = new AbortController();
    this.abort = abort;
    let ticket: AttachTicketResponse;
    try {
      ticket = await this.ports.mintTicket(this.address, abort.signal, this.requestedMode);
    } catch (error) {
      if (epoch !== this.generation || abort.signal.aborted || isAbortError(error)) return;
      this.abort = null;
      this.handleFailure(
        epoch,
        classifyTicketError(error),
        `ticket mint failed: ${errorDetail(error)}`,
      );
      return;
    }
    if (epoch !== this.generation || abort.signal.aborted || this.destroyed) return;
    this.abort = null;

    const parsedTicket = parseAttachTicketResponse(ticket);
    if (!parsedTicket) {
      this.handleFailure(
        epoch,
        { reason: "protocol_error", canRetry: true, autoReconnect: true },
        "attach-ticket response failed strict validation",
      );
      return;
    }
    this.liveMode = parsedTicket.mode;
    const gridHint =
      parsedTicket.mode === ATTACH_MODE_INTERACTIVE
        ? { cols: this.gridCols, rows: this.gridRows }
        : undefined;
    let ws: AttachWebSocketLike;
    try {
      ws = this.ports.createWebSocket(
        attachWebSocketUrl(this.ports.location, this.address, gridHint),
        attachSubprotocols(parsedTicket.ticket),
      );
    } catch (error) {
      if (epoch === this.generation) {
        this.handleFailure(
          epoch,
          { reason: "network_error", canRetry: true, autoReconnect: true },
          `WebSocket construction failed: ${errorDetail(error)}`,
        );
      }
      return;
    }

    this.ws = ws;
    const connId = ++this.connSeq;
    const binaryCtx: AttachBinaryContext = {
      connId,
      isActive: () => !this.destroyed && this.ws === ws && epoch === this.generation,
      ack: (bytes) => this.sendAckOn(ws, bytes),
    };
    if ("binaryType" in ws)
      try {
        ws.binaryType = "arraybuffer";
      } catch {
        /* noop */
      }
    ws.onopen = () => this.handleOpen(epoch, ws);
    ws.onmessage = (event) => this.handleMessage(epoch, event?.data, binaryCtx);
    ws.onerror = () => undefined;
    ws.onclose = (event) => this.handleClose(epoch, ws, event?.code, event?.reason);
  }

  private handleOpen(epoch: number, ws: AttachWebSocketLike): void {
    if (epoch !== this.generation) {
      this.detachAndClose(ws, ATTACH_CLOSE_NORMAL, "stale epoch open");
      return;
    }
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

  private handleMessage(epoch: number, data: unknown, ctx: AttachBinaryContext): void {
    if (epoch !== this.generation || this.destroyed) return;
    if (typeof data === "string") {
      const msg = parseAttachTextMessage(data);
      if (!msg) return;
      this.clearScheduledTimer();
      if (msg.type === "ready") {
        this.attemptsStarted = 0;
        this.pausedHidden = false;
        this.liveMode = msg.mode;
        this.gridCols = msg.cols;
        this.gridRows = msg.rows;
        this.emitState("live", "ready", false, {
          attempt: 0,
          cols: msg.cols,
          rows: msg.rows,
          mode: msg.mode,
        });
        this.ports.onReady?.(msg);
      } else {
        this.emitState("live", "ready", false, {
          attempt: 0,
          cols: msg.cols,
          rows: msg.rows,
          mode: this.liveMode,
        });
        this.ports.onSize?.(msg);
      }
      return;
    }
    const bytes = normalizeBinary(data);
    if (bytes) this.ports.onBinary?.(bytes, ctx);
  }

  private handleClose(
    epoch: number,
    ws: AttachWebSocketLike,
    code: number | undefined,
    reason: string | undefined,
  ): void {
    if (epoch !== this.generation) return;
    if (this.ws === ws) this.ws = null;
    this.handleFailure(
      epoch,
      classifyCloseCode(code),
      reason ? `close ${code ?? "?"}: ${reason}` : `close code ${code ?? "missing"}`,
    );
  }

  private handleFailure(epoch: number, c: AttachClassification, detail?: string): void {
    if (epoch !== this.generation || this.destroyed) return;
    this.clearScheduledTimer();
    if (c.unauthorized) this.ports.onUnauthorized?.();
    if (!c.autoReconnect) {
      this.emitFallback(epoch, c, detail);
      if (c.reason === "terminal_exited") this.ports.onTerminalExited?.();
      return;
    }
    if (this.attemptsStarted >= ATTACH_MAX_ATTEMPTS) {
      this.emitFallback(
        epoch,
        { reason: "retries_exhausted", canRetry: true, autoReconnect: false },
        `after ${ATTACH_MAX_ATTEMPTS} attempts: ${c.reason}${detail ? ` (${detail})` : ""}`,
      );
      return;
    }
    const delayMs = reconnectDelayMs(
      Math.max(1, this.attemptsStarted),
      this.ports.random ?? Math.random,
    );
    const hidden = this.isDocumentHidden();
    this.pausedHidden = hidden;
    this.emitState("reconnecting", c.reason, true, {
      attempt: this.attemptsStarted + 1,
      delayMs,
      pausedHidden: hidden,
      detail: detail || undefined,
    });
    if (hidden) return;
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

export function normalizeBinary(data: unknown): ArrayBuffer | null {
  if (data instanceof ArrayBuffer) return data;
  if (ArrayBuffer.isView(data)) {
    const view = data as ArrayBufferView;
    return view.buffer.slice(view.byteOffset, view.byteOffset + view.byteLength) as ArrayBuffer;
  }
  return null;
}

export function terminalMachine(address: string): string | null {
  const trimmed = address.trim();
  if (!trimmed) return null;
  const slash = trimmed.indexOf("/");
  if (slash > 0) return trimmed.slice(0, slash);
  const colon = trimmed.indexOf(":");
  return colon > 0 ? trimmed.slice(0, colon) : null;
}

export interface AttachDiagnostic {
  readonly headline: string;
  readonly hint: string;
  readonly rawDetail: string | null;
}

const REASON_DETAIL: Partial<Record<AttachReason, string>> = {
  ticket_bad_request: "HTTP 400",
  ticket_unauthorized: "HTTP 401",
  ticket_forbidden: "HTTP 403",
  ticket_not_found: "HTTP 404",
  ticket_rate_limited: "HTTP 429",
  ticket_unavailable: "HTTP 503",
  ticket_server_error: "HTTP 5xx",
  bad_gateway: "close 1014",
  internal_error: "close 1011",
  drain: "close 1012",
  service_restart: "close 1012",
  policy_closed: "close 1008",
  protocol_error: "close 1002",
  going_away: "close 1001",
  abnormal_closure: "close 1006",
  terminal_exited: "close 1000",
  retries_exhausted: "reconnect limit",
  network_error: "network",
};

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
  return REASON_DETAIL[reason] ?? null;
}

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
  const d = (zhH: string, enH: string, zhHint?: string, enHint?: string): AttachDiagnostic => ({
    headline: tr(locale, zhH, enH),
    hint: zhHint !== undefined && enHint !== undefined ? tr(locale, zhHint, enHint) : bridgeHint,
    rawDetail,
  });
  switch (state.reason) {
    case "terminal_exited":
      return d(
        "终端进程已退出，已保留最后画面",
        "Terminal process exited; snapshot preserved",
        "终端会话已结束，可在下方查看保留画面与事件记录。",
        "The session has ended. Review the preserved screen or events below.",
      );
    case "ticket_not_found":
      return d(
        "终端不存在或已释放（404）",
        "Terminal not found or released (404)",
        "可能尚未创建实时入口或刚刚退出；请刷新终端列表后再试。",
        "The terminal endpoint may not exist or already exited. Refresh the terminal list and retry.",
      );
    case "ticket_unauthorized":
      return d(
        "登录凭据已失效（401）",
        "Session unauthorized (401)",
        "请重新验证访问令牌或刷新页面后再试。",
        "Re-verify your access token or refresh the page before retrying.",
      );
    case "ticket_forbidden":
      return d(
        "当前凭据无权接入此终端（403）",
        "Forbidden to attach to this terminal (403)",
        "只读或外部受限凭据不能建立终端实时流，请使用有权限的设备令牌。",
        "Read-only or restricted tokens cannot attach to this terminal. Use an operator device token.",
      );
    case "ticket_bad_request":
      return d(
        "终端地址无效（400）",
        "Invalid terminal address (400)",
        "请检查 URL 中的终端地址格式，并从侧栏重新选择终端。",
        "Verify the terminal address in the route and reselect from the sidebar.",
      );
    case "ticket_rate_limited":
      return d(
        "实时连接过于频繁（429）",
        "Too many attach requests (429)",
        "服务端正在限流，稍候几秒后会自动或手动重连。",
        "The server rate-limited attach tickets. Wait a moment and retry.",
      );
    case "ticket_unavailable":
      return d("终端实时桥接暂不可用（503）", "Live terminal bridge unavailable (503)");
    case "ticket_server_error":
    case "bad_gateway":
    case "internal_error":
      return d("实时网关通信异常（502 / 5xx）", "Live attach gateway error (502 / 5xx)");
    case "retries_exhausted":
      return d(
        `连续 ${state.maxAttempts} 次自动重连失败`,
        `Auto-reconnect failed after ${state.maxAttempts} attempts`,
      );
    case "network_error":
    case "abnormal_closure":
    case "going_away":
      return d(
        "实时 WebSocket 链路中断（1006 / 网络异常）",
        "Live WebSocket connection dropped (1006 / network)",
      );
    case "drain":
    case "service_restart":
      return d(
        "控制面或节点正在重启（1012）",
        "Control plane or node restarting (1012)",
        "服务重启期间已保留最新画面，系统恢复后将自动重连。",
        "Service restart in progress; the latest screen stays visible while auto-reconnect runs.",
      );
    case "policy_closed":
    case "protocol_error":
      return d(
        "实时协议或策略校验未通过（1008 / 1002）",
        "Protocol or policy rejection (1008 / 1002)",
        "控制面与节点端或浏览器协议版本可能不一致，请刷新页面或重试。",
        "Control plane, node bridge, or browser protocol version may mismatch. Reload the page or retry.",
      );
    default:
      return d("实时屏幕暂未连接", "Live screen not connected");
  }
}
