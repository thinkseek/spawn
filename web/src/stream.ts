// Live SSE stream (`GET /api/stream`) with HTML SseParser, Probe-Before-Reconnect,
// cross-tab Web Locks leadership, and exhaustive event→domain→topic routing.

export const STREAM_URL = "/api/stream";
export const LOCK_NAME = "spawn.stream.leader";
export const CHANNEL_NAME = "spawn.stream";
export const BACKOFF_MIN_MS = 1_000;
export const BACKOFF_MAX_MS = 30_000;
export const STALE_MS = 40_000;
export const UNAUTHORIZED_RETRY_MS = 60_000;
export const PROBE_URL = "/api/auth/session";
export const PROBE_QUIET_MS = 20_000;
export const PROBE_TIMEOUT_MS = 5_000;
export const PROBE_GRACE_MS = 20_000;

export interface SseFrame {
  event: string;
  data: string;
  id: string | null;
  retry: number | null;
}

export class SseParser {
  private buffer = "";
  private started = false;
  private pendingCr = false;
  private event = "";
  private data: string[] = [];
  private hasData = false;
  private retry: number | null = null;
  lastEventId: string | null = null;

  feed(chunk: string): SseFrame[] {
    let text = chunk;
    if (!this.started && text.length > 0) {
      this.started = true;
      if (text.charCodeAt(0) === 0xfeff) text = text.slice(1);
    }
    if (this.pendingCr) {
      this.pendingCr = false;
      if (text.startsWith("\n")) text = text.slice(1);
    }
    this.buffer += text;
    const frames: SseFrame[] = [];
    let start = 0;
    for (let i = 0; i < this.buffer.length; i += 1) {
      const code = this.buffer.charCodeAt(i);
      if (code !== 10 && code !== 13) continue;
      const line = this.buffer.slice(start, i);
      if (code === 13) {
        if (i + 1 === this.buffer.length) this.pendingCr = true;
        else if (this.buffer.charCodeAt(i + 1) === 10) i += 1;
      }
      start = i + 1;
      const frame = this.line(line);
      if (frame) frames.push(frame);
    }
    this.buffer = this.buffer.slice(start);
    return frames;
  }

  private line(line: string): SseFrame | null {
    if (line === "") return this.dispatch();
    if (line.startsWith(":")) return null;
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    let value = colon === -1 ? "" : line.slice(colon + 1);
    if (value.startsWith(" ")) value = value.slice(1);
    if (field === "event") this.event = value;
    else if (field === "data") {
      this.data.push(value);
      this.hasData = true;
    } else if (field === "id") {
      if (!value.includes("\u0000")) this.lastEventId = value;
    } else if (field === "retry" && /^\d+$/.test(value)) {
      this.retry = Number(value);
    }
    return null;
  }

  private dispatch(): SseFrame | null {
    const frame: SseFrame | null = this.hasData
      ? {
          event: this.event || "message",
          data: this.data.join("\n"),
          id: this.lastEventId,
          retry: this.retry,
        }
      : this.retry !== null
        ? { event: "", data: "", id: this.lastEventId, retry: this.retry }
        : null;
    this.event = "";
    this.data = [];
    this.hasData = false;
    this.retry = null;
    return frame;
  }
}

export interface ServerStall {
  readonly duration_ms: number;
  readonly detected_at_ms: number;
  readonly load_1m: number | null;
  readonly cpu_count: number | null;
}

export type LiveSignal =
  | { kind: "event"; id: number; name: string; data: unknown }
  | { kind: "cost" }
  | { kind: "ready"; latest_event_id: number | null; replayed: number; recent_stall?: ServerStall }
  | { kind: "resync"; reason: string; latest_event_id: number | null }
  | { kind: "status"; status: LiveStatus };

export type LiveState =
  | "idle"
  | "paused"
  | "connecting"
  | "live"
  | "probing"
  | "retrying"
  | "unauthorized";
export interface LiveStatus {
  state: LiveState;
  retry_at_ms: number | null;
  attempt: number;
  error: string | null;
  leader: boolean;
  last_event_id: number | null;
}

export type TransportHealth =
  | { readonly kind: "connecting" }
  | { readonly kind: "connected" }
  | { readonly kind: "probing" }
  | {
      readonly kind: "backoff_reconnecting";
      readonly attempt: number;
      readonly nextRetryAtMs: number | null;
      readonly reason: string | null;
    }
  | { readonly kind: "auth_blocked" };

export function transportHealth(status: LiveStatus): TransportHealth {
  switch (status.state) {
    case "live":
      return { kind: "connected" };
    case "probing":
      return { kind: "probing" };
    case "retrying":
      return {
        kind: "backoff_reconnecting",
        attempt: status.attempt,
        nextRetryAtMs: status.retry_at_ms,
        reason: status.error,
      };
    case "unauthorized":
      return { kind: "auth_blocked" };
    case "idle":
    case "paused":
    case "connecting":
      return { kind: "connecting" };
  }
}

export const transportUp = (health: TransportHealth): boolean =>
  health.kind === "connected" || health.kind === "probing";

export function backoffMs(
  attempt: number,
  random: number,
  min = BACKOFF_MIN_MS,
  max = BACKOFF_MAX_MS,
): number {
  const ceiling = Math.min(max, min * 2 ** Math.max(0, Math.min(attempt, 30)));
  return Math.round(ceiling / 2 + (ceiling / 2) * Math.min(Math.max(random, 0), 1));
}

export const streamUrl = (base: string, lastId: number | null): string =>
  lastId === null ? base : `${base}${base.includes("?") ? "&" : "?"}after=${lastId}`;

export function streamHeaders(
  page: Record<string, string>,
  lastId: number | null,
): Record<string, string> {
  const headers: Record<string, string> = {
    ...page,
    Accept: "text/event-stream",
    "Cache-Control": "no-cache",
  };
  if (lastId !== null) headers["Last-Event-ID"] = String(lastId);
  return headers;
}

const wholeId = (v: unknown): number | null =>
  typeof v === "number" && Number.isSafeInteger(v) && v >= 0 ? v : null;
const json = (t: string): unknown => {
  try {
    return JSON.parse(t);
  } catch {
    return null;
  }
};
const record = (v: unknown): Record<string, unknown> =>
  v !== null && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {};

function serverStall(v: unknown): ServerStall | null {
  const b = record(v);
  const duration_ms = wholeId(b.duration_ms);
  const detected_at_ms = wholeId(b.detected_at_ms);
  if (duration_ms === null || detected_at_ms === null) return null;
  return {
    duration_ms,
    detected_at_ms,
    load_1m: typeof b.load_1m === "number" && Number.isFinite(b.load_1m) ? b.load_1m : null,
    cpu_count: wholeId(b.cpu_count) || null,
  };
}

export function frameSignal(
  frame: SseFrame,
  cursor: number | null,
): { signal: LiveSignal | null; cursor: number | null } {
  if (frame.event === "ready") {
    const b = record(json(frame.data));
    const latest = wholeId(b.latest_event_id);
    const stall = serverStall(b.recent_stall);
    return {
      signal: {
        kind: "ready",
        latest_event_id: latest,
        replayed: wholeId(b.replayed) ?? 0,
        ...(stall && { recent_stall: stall }),
      },
      cursor: cursor ?? latest,
    };
  }
  if (frame.event === "resync") {
    const b = record(json(frame.data));
    const reason = typeof b.reason === "string" ? b.reason : "resync";
    const latest = wholeId(b.latest_event_id);
    return {
      signal: { kind: "resync", reason, latest_event_id: latest },
      cursor: reason === "slow_consumer" ? cursor : latest,
    };
  }
  if (frame.event === "cost") return { signal: { kind: "cost" }, cursor };
  if (frame.event === "") return { signal: null, cursor };
  const id = frame.id !== null && /^\d+$/.test(frame.id) ? Number(frame.id) : null;
  if (id === null || !Number.isSafeInteger(id) || (cursor !== null && id <= cursor))
    return { signal: null, cursor };
  return { signal: { kind: "event", id, name: frame.event, data: json(frame.data) }, cursor: id };
}

export type LiveTopic =
  | "fleet"
  | "overview"
  | "attention"
  | "missions"
  | "nodes"
  | "approvals"
  | "alerts"
  | "core_lines";
export const ALL_TOPICS: readonly LiveTopic[] = [
  "fleet",
  "overview",
  "attention",
  "missions",
  "nodes",
  "approvals",
  "alerts",
  "core_lines",
];

export const EVENT_NAMES = [
  "session.native_started",
  "session.compacted",
  "session.linked",
  "message.received",
  "message.typed",
  "message.taken",
  "message.acted",
  "tool.started",
  "tool.completed",
  "tool.failed",
  "turn.stopped",
  "model.usage",
  "turn.failed",
  "job.started",
  "job.ended",
  "execution.started",
  "execution.terminal_started",
  "execution.ended",
  "execution.end_stalled",
  "execution.unmounting",
  "command.step",
  "artifact.committed",
  "artifact.branch_recreated",
  "merge.conflicted",
  "archive.failed",
  "archive.resumed",
  "command.accepted",
  "command.finished",
  "screen.observed",
  "observation.recorded",
  "control.recorded",
  "node.recorded",
  "grading.recorded",
  "agent.observed",
  "agent.queue_updated",
] as const;
export type EventName = (typeof EVENT_NAMES)[number];

export const CONTROL_RECORD_TYPES = [
  "mission.added",
  "mission.configured",
  "mission.closed",
  "mission.halted",
  "mission.resumed",
  "mission.paused",
  "mission.unpaused",
  "task.assigned",
  "task.delivered",
  "task.reported",
  "task.report_unfinished",
  "task.fork_failed",
  "task.reviewed",
  "task.rerouted",
  "task.restarted",
  "task.cancelled",
  "task.stolen",
  "task.aborted",
  "task.over_budget",
  "task.gated",
  "task.shadow_gated",
  "task.held",
  "task.released",
  "task.landed",
  "task.contracted",
  "task.drifted",
  "decision.recorded",
  "resident.proposed",
  "resident.approved",
  "resident.retired",
  "objective.solved",
  "objective.verified",
  "objective.retired",
  "source.moved",
  "source.held",
  "source.released",
  "source.hold_expired",
  "source.push_requested",
  "source.push_refused",
  "source.push_no_verdict",
  "source.main_red",
  "source.main_probe",
  "source.main_green",
  "integrator.started",
  "integrator.draining",
  "integrator.drained",
  "integrator.drain_expired",
  "host.disk",
  "host.storage",
  "host.core_lines",
  "host.storage_bytes",
  "host.judge",
  "host.gc",
  "host.messages_marked",
  "host.loop_started",
  "execution.interrupted",
  "execution.cleared",
  "alert.fired",
  "alert.updated",
  "alert.judged",
  "alert.cleared",
  "deploy.finished",
  "backup.dumped",
  "backup.bundled",
  "backup.verified",
  "backup.stored",
  "backup.drilled.transcripts",
  "backup.drilled.missions",
  "backup.drilled.controllers",
  "backup.drilled.sync",
  "legacy.imported",
  "follow_up.set",
  "follow_up.cancelled",
  "follow_up.told",
] as const;
export type ControlRecordType = (typeof CONTROL_RECORD_TYPES)[number];

export type LiveDomain =
  | "session"
  | "engine_output"
  | "command"
  | "work"
  | "grading"
  | "alert"
  | "node"
  | "host"
  | "backup"
  | "deploy"
  | "cost";

const EVENT_DOMAIN: { readonly [Name in Exclude<EventName, "control.recorded">]: LiveDomain } = {
  "session.native_started": "session",
  "session.compacted": "session",
  "session.linked": "session",
  "message.received": "session",
  "message.typed": "session",
  "message.taken": "session",
  "message.acted": "session",
  "tool.started": "engine_output",
  "tool.completed": "engine_output",
  "tool.failed": "engine_output",
  "turn.stopped": "engine_output",
  "model.usage": "engine_output",
  "turn.failed": "engine_output",
  "job.started": "engine_output",
  "job.ended": "engine_output",
  "execution.started": "session",
  "execution.terminal_started": "session",
  "execution.ended": "session",
  "execution.end_stalled": "session",
  "execution.unmounting": "session",
  "command.step": "command",
  "command.accepted": "command",
  "command.finished": "command",
  "artifact.committed": "session",
  "artifact.branch_recreated": "session",
  "merge.conflicted": "session",
  "archive.failed": "session",
  "archive.resumed": "session",
  "screen.observed": "session",
  "observation.recorded": "session",
  "node.recorded": "node",
  "grading.recorded": "grading",
  "agent.observed": "session",
  "agent.queue_updated": "session",
};

const CONTROL_RECORD_DOMAIN: { readonly [Type in ControlRecordType]: LiveDomain } = {
  "mission.added": "work",
  "mission.configured": "work",
  "mission.closed": "work",
  "mission.halted": "work",
  "mission.resumed": "work",
  "mission.paused": "work",
  "mission.unpaused": "work",
  "task.assigned": "work",
  "task.delivered": "work",
  "task.reported": "work",
  "task.report_unfinished": "work",
  "task.fork_failed": "work",
  "task.reviewed": "work",
  "task.rerouted": "work",
  "task.restarted": "work",
  "task.cancelled": "work",
  "task.stolen": "work",
  "task.aborted": "work",
  "task.over_budget": "work",
  "task.gated": "work",
  "task.shadow_gated": "work",
  "task.held": "work",
  "task.released": "work",
  "task.landed": "work",
  "task.contracted": "work",
  "task.drifted": "work",
  "decision.recorded": "work",
  "resident.proposed": "work",
  "resident.approved": "work",
  "resident.retired": "work",
  "objective.solved": "work",
  "objective.verified": "work",
  "objective.retired": "work",
  "source.moved": "work",
  "source.held": "work",
  "source.released": "work",
  "source.hold_expired": "work",
  "source.push_requested": "work",
  "source.push_refused": "work",
  "source.push_no_verdict": "work",
  "source.main_red": "work",
  "source.main_probe": "work",
  "source.main_green": "work",
  "integrator.started": "work",
  "integrator.draining": "work",
  "integrator.drained": "work",
  "integrator.drain_expired": "work",
  "host.disk": "host",
  "host.storage": "host",
  "host.core_lines": "host",
  "host.storage_bytes": "host",
  "host.judge": "host",
  "host.gc": "host",
  "host.messages_marked": "host",
  "host.loop_started": "host",
  "execution.interrupted": "session",
  "execution.cleared": "session",
  "alert.fired": "alert",
  "alert.updated": "alert",
  "alert.judged": "alert",
  "alert.cleared": "alert",
  "deploy.finished": "deploy",
  "backup.dumped": "backup",
  "backup.bundled": "backup",
  "backup.verified": "backup",
  "backup.stored": "backup",
  "backup.drilled.transcripts": "backup",
  "backup.drilled.missions": "backup",
  "backup.drilled.controllers": "backup",
  "backup.drilled.sync": "backup",
  "legacy.imported": "work",
  "follow_up.set": "work",
  "follow_up.cancelled": "work",
  "follow_up.told": "work",
};

export const BOARD_READS: Readonly<Record<LiveTopic, readonly LiveDomain[]>> = {
  overview: ["session", "engine_output", "command", "work"],
  fleet: ["session", "engine_output", "command", "work", "host", "backup"],
  attention: ["session", "engine_output", "command", "work", "alert", "host"],
  approvals: ["session", "engine_output", "command", "work", "grading"],
  missions: ["engine_output", "work", "grading"],
  alerts: ["alert"],
  nodes: ["node", "cost"],
  core_lines: ["host", "backup", "deploy", "alert"],
};

export const recordDomain = (type: string | null): LiveDomain | null =>
  type !== null && (CONTROL_RECORD_TYPES as readonly string[]).includes(type)
    ? CONTROL_RECORD_DOMAIN[type as ControlRecordType]
    : null;

export function recordType(data: unknown): string | null {
  const t = record(record(record(data).detail).record).type;
  return typeof t === "string" && t !== "" ? t : null;
}

export function eventDomain(name: string, data: unknown): LiveDomain | null {
  if (!(EVENT_NAMES as readonly string[]).includes(name)) return null;
  return name === "control.recorded"
    ? recordDomain(recordType(data))
    : EVENT_DOMAIN[name as Exclude<EventName, "control.recorded">];
}

const boardsReading = (domain: LiveDomain): readonly LiveTopic[] =>
  ALL_TOPICS.filter((t) => BOARD_READS[t].includes(domain));

export function topicsOf(signal: LiveSignal): readonly LiveTopic[] {
  switch (signal.kind) {
    case "status":
      return [];
    case "resync":
      return ALL_TOPICS;
    case "ready":
      return signal.replayed > 0 ? ALL_TOPICS : ["nodes"];
    case "cost":
      return boardsReading("cost");
    case "event": {
      const domain = eventDomain(signal.name, signal.data);
      return domain === null ? ALL_TOPICS : boardsReading(domain);
    }
  }
}

export interface ChannelLike {
  postMessage(message: unknown): void;
  addEventListener(type: "message", listener: (event: { data: unknown }) => void): void;
  close(): void;
}
export interface LocksLike {
  request(name: string, callback: () => Promise<void>): Promise<unknown>;
}
export interface VisibilityLike {
  visibilityState: string;
  addEventListener(type: "visibilitychange", listener: () => void): void;
}

export interface LiveDeps {
  fetch: (
    url: string,
    init: { headers: Record<string, string>; signal: AbortSignal; cache: "no-store" },
  ) => Promise<{
    ok: boolean;
    status: number;
    body: {
      getReader(): {
        read(): Promise<{ done: boolean; value?: Uint8Array }>;
        cancel(): Promise<void>;
      };
    } | null;
  }>;
  headers: () => Record<string, string>;
  url?: string;
  channel?: (() => ChannelLike | null) | null;
  locks?: LocksLike | null;
  document?: VisibilityLike | null;
  online?: { addEventListener(type: "online" | "offline", listener: () => void): void } | null;
  now?: () => number;
  random?: () => number;
  setTimer?: (callback: () => void, ms: number) => unknown;
  clearTimer?: (timer: unknown) => void;
}

type Wire = { type: "signal"; signal: LiveSignal } | { type: "hello" } | { type: "wake" };

export class LiveStream {
  private readonly deps: Required<Omit<LiveDeps, "channel" | "locks" | "document" | "online">> &
    Pick<LiveDeps, "channel" | "locks" | "document" | "online">;
  private readonly listeners = new Set<(signal: LiveSignal) => void>();
  private channel: ChannelLike | null = null;
  private started = false;
  private leader = false;
  private cursor: number | null = null;
  private attempt = 0;
  private retryFloor = BACKOFF_MIN_MS;
  private timer: unknown = null;
  private staleTimer: unknown = null;
  private abort: AbortController | null = null;
  private lastByteAt = 0;
  private chunksRead = 0;
  private solo = false;
  private paused = false;
  private stopped = false;
  private lockRequested = false;
  private releaseLock: (() => void) | null = null;
  private reconnectNow = false;
  private probeAbort: AbortController | null = null;
  private current: LiveStatus = {
    state: "idle",
    retry_at_ms: null,
    attempt: 0,
    error: null,
    leader: false,
    last_event_id: null,
  };

  constructor(deps: LiveDeps) {
    this.deps = {
      url: STREAM_URL,
      now: () => Date.now(),
      random: Math.random,
      setTimer: (cb, ms) => setTimeout(cb, ms),
      clearTimer: (t) => clearTimeout(t as ReturnType<typeof setTimeout>),
      ...deps,
    };
  }

  get status(): LiveStatus {
    return this.current;
  }
  get lastEventId(): number | null {
    return this.cursor;
  }

  subscribe(listener: (signal: LiveSignal) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  start(): void {
    this.stopped = false;
    if (this.started) {
      this.paused = false;
      this.attempt = 0;
      if (!this.solo && !this.leader) return this.requestLeadership();
      if (!this.leader) return this.wake();
      if (this.solo && this.hidden()) {
        this.paused = true;
        return this.setStatus({ state: "paused", retry_at_ms: null, leader: true });
      }
      if (this.abort !== null) {
        this.reconnectNow = true;
        return this.abort.abort();
      }
      this.clear();
      void this.connect();
      return;
    }
    this.started = true;
    try {
      this.channel = this.deps.channel?.() ?? null;
    } catch {
      this.channel = null;
    }
    this.channel?.addEventListener("message", (e) => this.heard(e.data as Wire));
    this.deps.document?.addEventListener("visibilitychange", () => {
      if (this.deps.document?.visibilityState === "visible") this.wake();
      else if (this.solo) this.pause();
    });
    this.deps.online?.addEventListener("online", () => this.wake());
    this.deps.online?.addEventListener("offline", () => this.check(true));
    if (!(this.channel ? this.deps.locks : null)) {
      this.solo = true;
      this.leader = true;
      if (this.hidden()) {
        this.paused = true;
        return this.setStatus({ state: "paused", retry_at_ms: null, leader: true });
      }
      this.leader = false;
      return this.lead();
    }
    this.requestLeadership();
  }

  stop(): void {
    this.stopped = true;
    this.paused = true;
    this.reconnectNow = false;
    this.attempt = 0;
    this.clear();
    this.probeAbort?.abort();
    this.abort?.abort();
    if (!this.solo && this.leader) this.leader = false;
    const rel = this.releaseLock;
    this.releaseLock = null;
    rel?.();
    this.setStatus({ state: "idle", retry_at_ms: null, error: null, leader: this.leader });
  }

  private requestLeadership(): void {
    const locks = this.channel ? this.deps.locks : null;
    if (!locks || this.lockRequested || this.stopped) return;
    this.lockRequested = true;
    this.setStatus({ state: "connecting", retry_at_ms: null, error: null, leader: false });
    this.post({ type: "hello" });
    locks
      .request(LOCK_NAME, () => {
        if (this.stopped) return Promise.resolve();
        this.lead();
        return new Promise<void>((resolve) => {
          this.releaseLock = resolve;
        });
      })
      .catch(() => {
        if (!this.stopped) this.lead();
      })
      .finally(() => {
        this.lockRequested = false;
        this.releaseLock = null;
        if (!this.stopped && !this.leader) this.requestLeadership();
      });
  }

  wake(): void {
    if (!this.started || this.stopped) return;
    if (!this.leader) return this.post({ type: "wake" });
    if (this.solo && this.hidden()) return;
    this.paused = false;
    if (this.abort !== null) return this.check(false);
    this.clear();
    this.attempt = 0;
    void this.connect();
  }

  private check(always: boolean): void {
    if (!this.started || this.stopped) return;
    if (!this.leader) {
      if (!always) this.post({ type: "wake" });
      return;
    }
    const controller = this.abort;
    if (!controller || (!always && this.deps.now() - this.lastByteAt < PROBE_QUIET_MS)) return;
    void this.probe(controller);
  }

  private async probe(stream: AbortController): Promise<void> {
    if (this.probeAbort !== null) return;
    const probe = new AbortController();
    this.probeAbort = probe;
    const chunksBefore = this.chunksRead;
    if (this.current.state === "live") this.setStatus({ state: "probing" });
    const timer = this.deps.setTimer(() => probe.abort(), PROBE_TIMEOUT_MS);
    let answered = false;
    try {
      const res = await this.deps.fetch(PROBE_URL, {
        headers: this.deps.headers(),
        signal: probe.signal,
        cache: "no-store",
      });
      answered = res.ok;
      void res.body
        ?.getReader()
        .cancel()
        .catch(() => undefined);
    } catch {
      answered = false;
    } finally {
      this.deps.clearTimer(timer);
      this.probeAbort = null;
    }
    if (this.abort !== stream || this.stopped) return;
    const heard = this.chunksRead !== chunksBefore;
    if (answered || heard) {
      if (!heard)
        this.lastByteAt = Math.max(this.lastByteAt, this.deps.now() - STALE_MS + PROBE_GRACE_MS);
      this.watchStale(stream);
      if (this.current.state === "probing") this.setStatus({ state: "live" });
      return;
    }
    this.reconnectNow = true;
    stream.abort();
  }

  private pause(): void {
    if (this.paused) return;
    this.paused = true;
    this.clear();
    this.abort?.abort();
    this.setStatus({ state: "paused", retry_at_ms: null, error: null });
  }

  private hidden(): boolean {
    return this.deps.document?.visibilityState === "hidden";
  }

  private lead(): void {
    if (this.leader) return;
    this.leader = true;
    this.setStatus({ leader: true });
    if (!this.stopped && !this.paused) void this.connect();
  }

  private heard(msg: Wire): void {
    if (this.stopped || !msg || typeof msg !== "object") return;
    if (msg.type === "hello") {
      if (this.leader)
        this.post({ type: "signal", signal: { kind: "status", status: this.current } });
      return;
    }
    if (msg.type === "wake") {
      if (this.leader) this.wake();
      return;
    }
    if (msg.type !== "signal" || this.leader) return;
    const s = msg.signal;
    if (s.kind === "status") {
      this.cursor = s.status.last_event_id ?? this.cursor;
      return this.setStatus({ ...s.status, leader: false });
    }
    if (s.kind === "event") this.cursor = Math.max(this.cursor ?? 0, s.id);
    if (s.kind === "resync") this.cursor = s.latest_event_id ?? this.cursor;
    this.emit(s);
  }

  private post(message: Wire): void {
    try {
      this.channel?.postMessage(message);
    } catch {
      /* closed channel */
    }
  }

  private emit(signal: LiveSignal): void {
    for (const l of [...this.listeners]) {
      try {
        l(signal);
      } catch {
        /* isolate listener */
      }
    }
  }

  private send(signal: LiveSignal): void {
    this.emit(signal);
    if (this.leader) this.post({ type: "signal", signal });
  }

  private setStatus(change: Partial<LiveStatus>): void {
    this.current = { ...this.current, ...change, last_event_id: this.cursor };
    this.send({ kind: "status", status: this.current });
  }

  private clear(): void {
    if (this.timer !== null) this.deps.clearTimer(this.timer);
    this.timer = null;
  }

  private schedule(error: string, unauthorized = false): void {
    this.clear();
    const wait = unauthorized
      ? UNAUTHORIZED_RETRY_MS
      : backoffMs(this.attempt, this.deps.random(), Math.max(BACKOFF_MIN_MS, this.retryFloor));
    this.attempt += 1;
    this.setStatus({
      state: unauthorized ? "unauthorized" : "retrying",
      retry_at_ms: this.deps.now() + wait,
      attempt: this.attempt,
      error,
    });
    this.timer = this.deps.setTimer(() => {
      this.timer = null;
      void this.connect();
    }, wait);
  }

  private watchStale(controller: AbortController): void {
    if (this.staleTimer !== null) this.deps.clearTimer(this.staleTimer);
    const wait = Math.max(0, STALE_MS - (this.deps.now() - this.lastByteAt));
    const dueAt = this.deps.now() + wait;
    this.staleTimer = this.deps.setTimer(() => {
      this.staleTimer = null;
      if (this.abort !== controller) return;
      const now = this.deps.now();
      if (now - this.lastByteAt < STALE_MS) this.watchStale(controller);
      else if (now - dueAt >= STALE_MS) void this.probe(controller);
      else controller.abort();
    }, wait);
  }

  private async connect(): Promise<void> {
    if (this.abort !== null) return;
    const controller = new AbortController();
    this.abort = controller;
    this.lastByteAt = this.deps.now();
    this.setStatus({ state: "connecting", retry_at_ms: null });
    let failure = "the stream ended";
    let unauthorized = false;
    this.watchStale(controller);
    try {
      const res = await this.deps.fetch(streamUrl(this.deps.url, this.cursor), {
        headers: streamHeaders(this.deps.headers(), this.cursor),
        signal: controller.signal,
        cache: "no-store",
      });
      if (res.status === 401) {
        unauthorized = true;
        failure = "HTTP 401: the token is missing or wrong";
      } else if (!res.ok || res.body === null) {
        failure = `HTTP ${res.status}`;
      } else {
        failure = await this.read(res.body.getReader(), controller);
        if (controller.signal.aborted) failure = "no keepalive: the stream went quiet";
      }
    } catch (cause) {
      failure = controller.signal.aborted
        ? "no keepalive: the stream went quiet"
        : cause instanceof Error
          ? cause.message
          : "the server was not reached";
    } finally {
      if (this.abort === controller) this.abort = null;
      if (this.staleTimer !== null) this.deps.clearTimer(this.staleTimer);
      this.staleTimer = null;
    }
    if (this.paused) return;
    if (this.reconnectNow) {
      this.reconnectNow = false;
      this.attempt = 0;
      void this.connect();
      return;
    }
    this.schedule(failure, unauthorized);
  }

  private async read(
    reader: { read(): Promise<{ done: boolean; value?: Uint8Array }>; cancel(): Promise<void> },
    controller: AbortController,
  ): Promise<string> {
    const parser = new SseParser();
    const decoder = new TextDecoder();
    controller.signal.addEventListener("abort", () => void reader.cancel().catch(() => undefined));
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return "the stream ended";
      this.lastByteAt = this.deps.now();
      this.chunksRead += 1;
      for (const frame of parser.feed(decoder.decode(value, { stream: true }))) {
        if (frame.retry !== null) this.retryFloor = frame.retry;
        const { signal, cursor } = frameSignal(frame, this.cursor);
        this.cursor = cursor;
        if (!signal) continue;
        if (signal.kind === "ready") {
          this.attempt = 0;
          this.setStatus({ state: "live", retry_at_ms: null, attempt: 0, error: null });
        }
        this.send(signal);
        if (signal.kind === "event" && this.current.last_event_id !== this.cursor) {
          this.current = { ...this.current, last_event_id: this.cursor };
        }
      }
    }
  }
}
