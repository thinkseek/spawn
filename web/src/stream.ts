// The live log (issue #91 P1b): `GET /api/stream`, Server-Sent Events read
// with `fetch()` and a `ReadableStream`, not `EventSource`, so the serve
// token goes in the `Authorization` header like every other API read and
// never in a query string (crates/spawn-cli/src/serve/stream.rs).
//
// - The parser ([`SseParser`]) is the HTML standard's event-stream
//   algorithm: lines end in CRLF, LF or CR (a CR at a chunk's end waits for
//   the next chunk), `data` lines join with LF, `id` sets the last event id,
//   `retry` takes digits only, a line starting with `:` is a comment
//   (`: keepalive`), an empty line dispatches.
// - Resume: every event's `id` is kept, and a reconnect sends it as both
//   `Last-Event-ID` and `?after=<id>` (the server takes the header first,
//   the same value), so nothing is missed or shown twice. `event: ready`
//   says the stream is live (and, with no cursor yet, where it starts);
//   `event: resync` says the server could not catch this page up (too far
//   behind, a reset log, a slow page): every view reads its board again.
// - Reconnect: a failed or ended stream is tried again after a pause that
//   doubles from the server's `retry:` (at least [`BACKOFF_MIN_MS`]) to
//   [`BACKOFF_MAX_MS`], jittered ([`backoffMs`]); a stream silent for
//   [`STALE_MS`] (the server's keepalive is every 15 s) is dropped and made
//   again. A page that shows again, or a network that comes back, connects
//   at once instead of waiting out its pause.
// - Probe-Before-Reconnect (issue #622): a page shown again, a network
//   back, a browser `offline` (often false on loopback and on waking from
//   sleep) or a stale timer that fired late (the machine slept) never
//   drops an open stream on its own say: the stream is first probed with
//   one light read ([`PROBE_URL`]). Only a probe that fails (or a 401)
//   makes the stream again; one that answers keeps the stream and its
//   cursor, and gives it [`PROBE_GRACE_MS`] to send its next keepalive.
// - Transport health ([`TransportHealth`], [`transportHealth`]) is this
//   module's alone: whether one board's read failed is that read's
//   (storePoll.ts `ResourceFreshness`), never the stream's.
// - Tabs share one stream: the tab holding the Web Lock [`LOCK_NAME`] is
//   the leader, reads the stream and forwards every signal to the others
//   over the `BroadcastChannel` [`CHANNEL_NAME`]; when it closes, the next
//   tab takes the lock and resumes from the last id it heard. Without Web
//   Locks (a plain-http origin other than localhost: Web Locks need a
//   secure context) or without `BroadcastChannel` each tab reads its own
//   stream, and closes it while the tab is hidden (resuming from its cursor
//   when it shows again), so open tabs never take every one of the
//   browser's six connections to the host.
//
// Pure: no React, no import, every browser API injected ([`LiveDeps`]), so
// web/test/stream.test.ts drives it with fakes.

export const STREAM_URL = "/api/stream";
export const LOCK_NAME = "spawn.stream.leader";
export const CHANNEL_NAME = "spawn.stream";
export const BACKOFF_MIN_MS = 1_000;
export const BACKOFF_MAX_MS = 30_000;
/** No byte for this long (two keepalives missed, and some) ends a stream. */
export const STALE_MS = 40_000;
/** A 401 or 403 is not worth trying every second: the token is wrong. */
export const UNAUTHORIZED_RETRY_MS = 60_000;
/** The light read that says whether the server answers this page
 * (crates/spawn-cli/src/serve: no database read past its token check). */
export const PROBE_URL = "/api/auth/session";
/** A stream quiet longer than this (one keepalive and some) is probed when
 * the page shows again or the network comes back. */
export const PROBE_QUIET_MS = 20_000;
/** A probe with no answer by then has failed. */
export const PROBE_TIMEOUT_MS = 5_000;
/** After a probe that answers, the stream has this long to send a byte
 * (a keepalive is every 15 s) before it is taken for dead. */
export const PROBE_GRACE_MS = 20_000;

/** One dispatched frame of an event stream. */
export interface SseFrame {
  event: string;
  data: string;
  /** The last event id after this frame (the stream's, kept across frames). */
  id: string | null;
  /** A `retry:` the frame carried, in milliseconds. */
  retry: number | null;
}

/** The event-stream parser of the HTML standard, fed text as it arrives. */
export class SseParser {
  private buffer = "";
  private started = false;
  private pendingCr = false;
  private event = "";
  private data: string[] = [];
  private hasData = false;
  private retry: number | null = null;
  lastEventId: string | null = null;

  /** The frames `chunk` completes, in order. */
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
    for (let at = 0; at < this.buffer.length; at += 1) {
      const code = this.buffer.charCodeAt(at);
      if (code !== 10 && code !== 13) continue;
      const line = this.buffer.slice(start, at);
      if (code === 13) {
        if (at + 1 === this.buffer.length) this.pendingCr = true;
        else if (this.buffer.charCodeAt(at + 1) === 10) at += 1;
      }
      start = at + 1;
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
    switch (field) {
      case "event":
        this.event = value;
        break;
      case "data":
        this.data.push(value);
        this.hasData = true;
        break;
      case "id":
        if (!value.includes("\u0000")) this.lastEventId = value;
        break;
      case "retry":
        if (/^\d+$/.test(value)) this.retry = Number(value);
        break;
      default:
        break;
    }
    return null;
  }

  private dispatch(): SseFrame | null {
    const frame: SseFrame | null = this.hasData
      ? { event: this.event || "message", data: this.data.join("\n"), id: this.lastEventId, retry: this.retry }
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

/** A stall the server recorded (crates/spawn-cli/src/serve/stall.rs): a
 * watchdog wake that ran long, with what the host said when it ended. */
export interface ServerStall {
  readonly duration_ms: number;
  readonly detected_at_ms: number;
  readonly load_1m: number | null;
  readonly cpu_count: number | null;
}

/** What the live stream tells its listeners. */
export type LiveSignal =
  /** One event of the log, as `/api/events` lists it. */
  | { kind: "event"; id: number; name: string; data: unknown }
  /** The cost record changed (a fold of the loop's cost step): the
   * server's `event: cost`, which carries no id and is no event of the log
   * (crates/spawn-cli/src/serve/stream.rs). */
  | { kind: "cost" }
  /** The stream is live: `replayed` events were caught up first, and, only
   * after a stall it remembers, what happened (`recent_stall`). */
  | { kind: "ready"; latest_event_id: number | null; replayed: number; recent_stall?: ServerStall }
  /** The page could not be caught up: read everything again. */
  | { kind: "resync"; reason: string; latest_event_id: number | null }
  | { kind: "status"; status: LiveStatus };

export type LiveState =
  | "idle"
  /** Closed while the tab is hidden (tabs not sharing one stream). */
  | "paused"
  | "connecting"
  | "live"
  /** Live, and being checked with one light read before any reconnect. */
  | "probing"
  | "retrying"
  | "unauthorized";

export interface LiveStatus {
  state: LiveState;
  /** When the next attempt is made, while retrying. */
  retry_at_ms: number | null;
  /** Failed attempts since the stream was last live (0 when live). */
  attempt: number;
  /** Why the last attempt failed, if it did. */
  error: string | null;
  /** This tab reads the stream itself (false: another tab shares it). */
  leader: boolean;
  last_event_id: number | null;
}

/** The transport's health, as the shell shows it (issue #622). */
export type TransportHealth =
  /** Not live yet, with no failure to say: starting, or closed while hidden. */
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

/** A stream status as its transport health. */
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

/** Whether signals flow: connected, or connected and being probed. */
export function transportUp(health: TransportHealth): boolean {
  return health.kind === "connected" || health.kind === "probing";
}

/** The pause before attempt `attempt` (0 first): `min` doubling to `max`,
 * between half and all of it (`random` in [0, 1)). */
export function backoffMs(attempt: number, random: number, min = BACKOFF_MIN_MS, max = BACKOFF_MAX_MS): number {
  const ceiling = Math.min(max, min * 2 ** Math.max(0, Math.min(attempt, 30)));
  return Math.round(ceiling / 2 + (ceiling / 2) * Math.min(Math.max(random, 0), 1));
}

/** The stream's URL resuming after `lastId` (`?after=<id>`), or `base`. */
export function streamUrl(base: string, lastId: number | null): string {
  if (lastId === null) return base;
  return `${base}${base.includes("?") ? "&" : "?"}after=${lastId}`;
}

/** The request headers of a stream resuming after `lastId`: the page's
 * own (the bearer token among them), asking for an event stream. */
export function streamHeaders(page: Record<string, string>, lastId: number | null): Record<string, string> {
  const headers: Record<string, string> = { ...page, Accept: "text/event-stream", "Cache-Control": "no-cache" };
  if (lastId !== null) headers["Last-Event-ID"] = String(lastId);
  return headers;
}

const wholeId = (value: unknown): number | null =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;

function json(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

const record = (value: unknown): Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : {};

/** The optional `recent_stall` of a `ready` frame, when it is well formed. */
function serverStall(value: unknown): ServerStall | null {
  const body = record(value);
  const duration = wholeId(body.duration_ms);
  const detected = wholeId(body.detected_at_ms);
  if (duration === null || detected === null) return null;
  const load = typeof body.load_1m === "number" && Number.isFinite(body.load_1m) ? body.load_1m : null;
  return { duration_ms: duration, detected_at_ms: detected, load_1m: load, cpu_count: wholeId(body.cpu_count) || null };
}

/** A frame as a signal, and the cursor after it (`cursor` before it). */
export function frameSignal(frame: SseFrame, cursor: number | null): { signal: LiveSignal | null; cursor: number | null } {
  if (frame.event === "ready") {
    const body = record(json(frame.data));
    const latest = wholeId(body.latest_event_id);
    const replayed = wholeId(body.replayed) ?? 0;
    const stall = serverStall(body.recent_stall);
    // Without a cursor the stream starts live at `latest`: a reconnect
    // resumes from there. With one, the replayed frames that follow move it.
    // A healthy `ready` has no `recent_stall`, so its signal is unchanged.
    return {
      signal: { kind: "ready", latest_event_id: latest, replayed, ...(stall && { recent_stall: stall }) },
      cursor: cursor ?? latest,
    };
  }
  if (frame.event === "resync") {
    const body = record(json(frame.data));
    const reason = typeof body.reason === "string" ? body.reason : "resync";
    const latest = wholeId(body.latest_event_id);
    // A slow page keeps its cursor (the reconnect catches it up); any
    // other resync goes on from the log's end now.
    const next = reason === "slow_consumer" ? cursor : latest;
    return { signal: { kind: "resync", reason, latest_event_id: latest }, cursor: next };
  }
  // No `id:` of its own (the parser's id is the last event's): taken
  // before an id is read, and the cursor stays.
  if (frame.event === "cost") return { signal: { kind: "cost" }, cursor };
  if (frame.event === "") return { signal: null, cursor };
  const id = frame.id !== null && /^\d+$/.test(frame.id) ? Number(frame.id) : null;
  if (id === null || !Number.isSafeInteger(id)) return { signal: null, cursor };
  if (cursor !== null && id <= cursor) return { signal: null, cursor };
  return { signal: { kind: "event", id, name: frame.event, data: json(frame.data) }, cursor: id };
}

/** What a view reads again for a signal: one per live board, each named
 * by the `useStorePoll(..., { live: [...] })` call (or the shared
 * `appStore.register({ topics })` resource) that reads it. */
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

/** Every name the log writes: spawn-core's `ACTIVE_EVENT_NAMES`
 * (crates/spawn-core/src/event.rs), which web/test/liveTopics.test.ts keeps
 * equal to this list. A name added there fails that test until it is here,
 * and then fails to type-check until [`EVENT_DOMAIN`] maps it. */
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

/** Every `control.recorded` record type: spawn-core's `ControlRecordKind`
 * (crates/spawn-core/src/control/kind.rs, `as_str`), kept equal by the
 * same test; mapped by [`CONTROL_RECORD_DOMAIN`]. */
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
  // Main gained the follow-up ledger (PRs #432/#438/#458) after this
  // topic model's base: set/cancel/told are mission work facts the
  // missions and Home reads cover (the resident pane and dispatcher are
  // the other consumers).
  "follow_up.set",
  "follow_up.cancelled",
  "follow_up.told",
] as const;

export type ControlRecordType = (typeof CONTROL_RECORD_TYPES)[number];

/** What a signal changed, by the store data the boards read:
 * - `session`: an agent's session, execution, pane, judgement, checkpoint
 *   or message;
 * - `engine_output`: what its engine wrote: a tool call, a turn's end, a
 *   model call's usage, a background job (the names a delivered task's
 *   activity reads, crates/spawn-postgres/src/activity.rs `TASK_ACTIVITY`);
 * - `command`: a command into a session;
 * - `work`: a mission, task, objective, resident, source, integrator or
 *   follow-up fact;
 * - `grading`: the grading catalog (`preset.*`: a task's tier);
 * - `alert`: an alert;
 * - `node`: a compute node (joined, heartbeat, lost...);
 * - `host`: a host fact (`host.disk`, `host.core_lines`...);
 * - `backup`: a backup copy, bundle or restore drill;
 * - `deploy`: a deploy;
 * - `cost`: the cost record (the server's `cost` frame, after a fold). */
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

/** What each event changes; `control.recorded` by its record's type
 * ([`CONTROL_RECORD_DOMAIN`]). Every name, no default: a name added to
 * [`EVENT_NAMES`] does not type-check until it is here. */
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
  "artifact.committed": "session",
  "artifact.branch_recreated": "session",
  "merge.conflicted": "session",
  "archive.failed": "session",
  "archive.resumed": "session",
  "command.accepted": "command",
  "command.finished": "command",
  "screen.observed": "session",
  "observation.recorded": "session",
  "node.recorded": "node",
  "grading.recorded": "grading",
  "agent.observed": "session",
  "agent.queue_updated": "session",
};

/** What each control record changes. Every type, no default. */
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

/** Which domains each board's read shows (its server reader in
 * crates/spawn-cli/src/serve.rs and serve/*.rs; web/test/liveTopics.test.ts
 * checks this against what each endpoint reads):
 * - `overview` `/api/overview`: every session's state and its log's newest
 *   event (`states()`: any event of the session), and the RSI summary of
 *   the objectives' mission (`objective_missions`);
 * - `fleet` `/api/fleet`: the agents (`fleet_board`, with their commands'
 *   deliveries and task labels), the health strip (`fleet_health`: tool
 *   calls, judgements, missions; `host_disk`, the storage report, kept ten
 *   minutes; `newest_backups`). Its nodes (fleet.ts `nodes`) are not among
 *   them: `/api/fleet` sends none;
 * - `attention` `/api/attention`: the dispatcher's plan (`dispatch_facts`,
 *   `stall_facts`: sessions, executions, commands, tasks, alerts), its
 *   record items (gates, objectives, holds, alert rows), disk escalations
 *   (`host_disk`) and labels;
 * - `approvals` `/api/approvals`: the sessions' panes and judgements, the
 *   mission board (each task's tier: the grading catalog), the resolver's
 *   commands;
 * - `missions` `/api/missions` and `/api/objectives`: the missions, tasks,
 *   objectives, residents and holds, each task's tier (the grading
 *   catalog) and a delivered task's activity (its engine's output since
 *   the delivery: `TASK_ACTIVITY`);
 * - `alerts` `/api/alerts?active=1`: the alerts;
 * - `nodes` `/api/hardware`: the nodes and their heartbeats, and the
 *   tokens and dollars of the cost record (`token_trend`);
 * - `core_lines` `/api/core-lines`: the backups' ages and the restore
 *   drills' verdicts, the `host.core_lines` trends and storage readings,
 *   the first deploy, the needs' judgements. Its performance, cost and
 *   intervention figures are kept a minute by the server (core_lines.rs),
 *   which its own minute's poll follows. */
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

const isEventName = (name: string): name is EventName => (EVENT_NAMES as readonly string[]).includes(name);

const isControlRecordType = (type: string): type is ControlRecordType =>
  (CONTROL_RECORD_TYPES as readonly string[]).includes(type);

/** What a `control.recorded` record of type `type` changed; null for a
 * type this page does not know (or none), which every board reads again
 * so nothing it might have changed stays stale. */
export function recordDomain(type: string | null): LiveDomain | null {
  return type !== null && isControlRecordType(type) ? CONTROL_RECORD_DOMAIN[type] : null;
}

/** What an event named `name` changed: a `control.recorded` one by its
 * record's type ([`recordDomain`]), any other by its name; null for a name
 * this page does not know (a newer server's), which every board reads
 * again. */
export function eventDomain(name: string, data: unknown): LiveDomain | null {
  if (!isEventName(name)) return null;
  if (name === "control.recorded") return recordDomain(recordType(data));
  return EVENT_DOMAIN[name];
}

/** A `control.recorded` event's record type, as `/api/events` lists it
 * (`{..., event_name, detail: {record: {type, ...}}}`); null without one. */
export function recordType(data: unknown): string | null {
  const type = record(record(record(data).detail).record).type;
  return typeof type === "string" && type !== "" ? type : null;
}

/** The boards that show `domain` ([`BOARD_READS`]). */
const boardsReading = (domain: LiveDomain): readonly LiveTopic[] =>
  ALL_TOPICS.filter((topic) => BOARD_READS[topic].includes(domain));

/** The topics a signal makes stale: an event's, every board that shows
 * its domain, or every board for one this page does not know; the cost
 * frame's, the boards that show the cost record; a resync or a catch-up
 * everything; a status none. */
export function topicsOf(signal: LiveSignal): readonly LiveTopic[] {
  switch (signal.kind) {
    case "status":
      return [];
    case "resync":
      return ALL_TOPICS;
    case "ready":
      // A returning browser with `replayed === 0` missed no *log* events,
      // but cost folds (`node.recorded` → the `cost` domain) are pushed as
      // non-log `cost` frames and are never part of the replay window. Its
      // Hardware board read the cost record before the disconnect, so force
      // the `nodes` topic (`/api/hardware`, node + cost reads) once on
      // ready even with nothing replayed (ADR-003 Finding 3).
      return signal.replayed > 0 ? ALL_TOPICS : ["nodes"];
    case "cost":
      return boardsReading("cost");
    case "event": {
      const domain = eventDomain(signal.name, signal.data);
      return domain === null ? ALL_TOPICS : boardsReading(domain);
    }
  }
}

/** The parts of a `BroadcastChannel` used. */
export interface ChannelLike {
  postMessage(message: unknown): void;
  addEventListener(type: "message", listener: (event: { data: unknown }) => void): void;
  close(): void;
}

/** The part of the Web Locks API used. */
export interface LocksLike {
  request(name: string, callback: () => Promise<void>): Promise<unknown>;
}

export interface VisibilityLike {
  visibilityState: string;
  addEventListener(type: "visibilitychange", listener: () => void): void;
}

export interface LiveDeps {
  fetch: (url: string, init: { headers: Record<string, string>; signal: AbortSignal; cache: "no-store" }) => Promise<{
    ok: boolean;
    status: number;
    body: { getReader(): { read(): Promise<{ done: boolean; value?: Uint8Array }>; cancel(): Promise<void> } } | null;
  }>;
  headers: () => Record<string, string>;
  url?: string;
  channel?: (() => ChannelLike | null) | null;
  locks?: LocksLike | null;
  document?: VisibilityLike | null;
  /** Where `online` and `offline` are heard (the window). */
  online?: { addEventListener(type: "online" | "offline", listener: () => void): void } | null;
  now?: () => number;
  random?: () => number;
  setTimer?: (callback: () => void, ms: number) => unknown;
  clearTimer?: (timer: unknown) => void;
}

type Wire =
  | { type: "signal"; signal: LiveSignal }
  | { type: "hello" }
  | { type: "wake" };

/** The live stream of one page, shared among its tabs (module doc). */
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
  /** Chunks read from any stream: a probe asks whether one came meanwhile. */
  private chunksRead = 0;
  /** Tabs do not share this stream: it is closed while the tab is hidden. */
  private solo = false;
  private paused = false;
  private stopped = false;
  private lockRequested = false;
  private releaseLock: (() => void) | null = null;
  /** The stream being ended is made again at once, without a pause. */
  private reconnectNow = false;
  /** The probe in flight (Probe-Before-Reconnect), if any. */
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
      setTimer: (callback, ms) => setTimeout(callback, ms),
      clearTimer: (timer) => clearTimeout(timer as ReturnType<typeof setTimeout>),
      ...deps,
    };
  }

  get status(): LiveStatus {
    return this.current;
  }

  /** The last event id this tab heard. */
  get lastEventId(): number | null {
    return this.cursor;
  }

  subscribe(listener: (signal: LiveSignal) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Begin (or resume after [`stop`]): lead when this tab gets the lock, else follow. */
  start(): void {
    this.stopped = false;
    if (this.started) {
      this.paused = false;
      this.attempt = 0;
      if (!this.solo && !this.leader) {
        this.requestLeadership();
        return;
      }
      if (!this.leader) {
        this.wake();
        return;
      }
      if (this.solo && this.hidden()) {
        this.paused = true;
        this.setStatus({ state: "paused", retry_at_ms: null, leader: true });
        return;
      }
      if (this.abort !== null) {
        this.reconnectNow = true;
        this.abort.abort();
        return;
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
    this.channel?.addEventListener("message", (event) => this.heard(event.data as Wire));
    this.deps.document?.addEventListener("visibilitychange", () => {
      if (this.deps.document?.visibilityState === "visible") this.wake();
      else if (this.solo) this.pause();
    });
    this.deps.online?.addEventListener("online", () => this.wake());
    // The browser's word that the network is gone is checked, never taken:
    // an open stream is probed and kept when the server still answers.
    this.deps.online?.addEventListener("offline", () => this.check(true));
    const locks = this.channel ? this.deps.locks : null;
    if (!locks) {
      this.solo = true;
      this.leader = true;
      if (this.hidden()) {
        this.paused = true;
        this.setStatus({ state: "paused", retry_at_ms: null, leader: true });
        return;
      }
      this.leader = false;
      this.lead();
      return;
    }
    this.requestLeadership();
  }

  /** Stop reconnecting, close any active stream, and release the shared lock if held. */
  stop(): void {
    this.stopped = true;
    this.paused = true;
    this.reconnectNow = false;
    this.attempt = 0;
    this.clear();
    this.probeAbort?.abort();
    this.abort?.abort();
    const stepDown = !this.solo && this.leader;
    if (stepDown) this.leader = false;
    const release = this.releaseLock;
    this.releaseLock = null;
    release?.();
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
        if (!this.stopped && !this.leader) {
          this.requestLeadership();
        }
      });
  }

  /** Connect now if this tab leads and is not connected (a page shown
   * again, a network back), and make a stale stream again at once; a
   * follower asks the leader. */
  wake(): void {
    if (!this.started || this.stopped) return;
    if (!this.leader) {
      this.post({ type: "wake" });
      return;
    }
    if (this.solo && this.hidden()) return;
    this.paused = false;
    if (this.abort !== null) {
      this.check(false);
      return;
    }
    this.clear();
    this.attempt = 0;
    void this.connect();
  }

  /** Probe-Before-Reconnect: an open stream quiet past [`PROBE_QUIET_MS`]
   * (or any open one, `always`) is checked with one light read; only a
   * failed check makes it again. A follower asks the leader to wake. */
  private check(always: boolean): void {
    if (!this.started || this.stopped) return;
    if (!this.leader) {
      if (!always) this.post({ type: "wake" });
      return;
    }
    const controller = this.abort;
    if (controller === null) return;
    if (!always && this.deps.now() - this.lastByteAt < PROBE_QUIET_MS) return;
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
      const response = await this.deps.fetch(PROBE_URL, {
        headers: this.deps.headers(),
        signal: probe.signal,
        cache: "no-store",
      });
      answered = response.ok;
      void response.body?.getReader().cancel().catch(() => undefined);
    } catch {
      answered = false;
    } finally {
      this.deps.clearTimer(timer);
      this.probeAbort = null;
    }
    // The stream ended (or was replaced) meanwhile: its own connect decides.
    if (this.abort !== stream || this.stopped) return;
    // A byte since the probe began proves the stream itself.
    const heard = this.chunksRead !== chunksBefore;
    if (answered || heard) {
      // Kept, with (unless it spoke meanwhile) one keepalive's grace before
      // the stale watch, armed again here, drops it.
      if (!heard) this.lastByteAt = Math.max(this.lastByteAt, this.deps.now() - STALE_MS + PROBE_GRACE_MS);
      this.watchStale(stream);
      if (this.current.state === "probing") this.setStatus({ state: "live" });
      return;
    }
    this.reconnectNow = true;
    stream.abort();
  }

  /** Close the stream while the tab is hidden (tabs not sharing one); the
   * cursor is kept, and [`wake`] resumes from it. */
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

  private heard(message: Wire): void {
    if (this.stopped || !message || typeof message !== "object") return;
    if (message.type === "hello") {
      if (this.leader) this.post({ type: "signal", signal: { kind: "status", status: this.current } });
      return;
    }
    if (message.type === "wake") {
      if (this.leader) this.wake();
      return;
    }
    if (message.type !== "signal" || this.leader) return;
    const signal = message.signal;
    if (signal.kind === "status") {
      this.cursor = signal.status.last_event_id ?? this.cursor;
      this.setStatus({ ...signal.status, leader: false });
      return;
    }
    if (signal.kind === "event") this.cursor = Math.max(this.cursor ?? 0, signal.id);
    if (signal.kind === "resync") this.cursor = signal.latest_event_id ?? this.cursor;
    this.emit(signal);
  }

  private post(message: Wire): void {
    try {
      this.channel?.postMessage(message);
    } catch {
      // A closed channel: this tab goes on alone.
    }
  }

  private emit(signal: LiveSignal): void {
    for (const listener of [...this.listeners]) {
      try {
        listener(signal);
      } catch {
        // One listener's mistake is not the stream's.
      }
    }
  }

  /** Tell this tab's listeners and, as the leader, the other tabs. */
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
    // Due when the last byte turns [`STALE_MS`] old.
    const wait = Math.max(0, STALE_MS - (this.deps.now() - this.lastByteAt));
    const dueAt = this.deps.now() + wait;
    this.staleTimer = this.deps.setTimer(() => {
      this.staleTimer = null;
      if (this.abort !== controller) return;
      const now = this.deps.now();
      if (now - this.lastByteAt < STALE_MS) {
        this.watchStale(controller);
      } else if (now - dueAt >= STALE_MS) {
        // The timer fired long after it was due: the machine slept, and the
        // silence says nothing of the stream. Probe it; the probe arms the
        // watch again or makes the stream again.
        void this.probe(controller);
      } else {
        controller.abort();
      }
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
    // Armed before the headers come: a server that never answers is a
    // stream gone quiet too.
    this.watchStale(controller);
    try {
      const response = await this.deps.fetch(streamUrl(this.deps.url, this.cursor), {
        headers: streamHeaders(this.deps.headers(), this.cursor),
        signal: controller.signal,
        cache: "no-store",
      });
      if (response.status === 401) {
        unauthorized = true;
        failure = "HTTP 401: the token is missing or wrong";
      } else if (!response.ok || response.body === null) {
        failure = `HTTP ${response.status}`;
      } else {
        failure = await this.read(response.body.getReader(), controller);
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
