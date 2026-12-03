// Local-first reactive resource store for the web client framework (issue
// #389). It composes two existing pure pieces:
//
// - [`Validated`](../validated.ts): ETag/If-None-Match reads with 304
//   structural sharing (a 304 returns the very same normalized object) and
//   the `no-cache` vs `max-age=1` cache-control split via [`markFresh`];
// - [`topicsOf`](../stream.ts): the SSE signal → board-topic mapping, so an
//   event only revalidates the resources tagged with the topics it changed.
//
// On top it adds: a URL registry with SSE topic tags and reference-counted
// subscriptions; a visibility/SSE-aware polling scheduler (fast poll while
// visible and the stream is down, 4× backstop while the stream is healthy,
// slow poll while hidden, paused when hidden *and* SSE healthy; immediate
// fresh revalidation on visibility return or SSE reconnect); and an
// optimistic mutation overlay with deterministic server reconciliation
// (`commitMutation` revalidates fresh and lets server truth replace the
// overlay; `rollbackMutation` drops it).
//
// Timers, clock and fetch are injectable, and the module imports no React or
// DOM API at module scope, so every behavior is tested in pure Node. The
// React binding is in `react.ts`.

import { Validated, markFresh } from "../validated.ts";
import type { FetchLike } from "../validated.ts";
import { topicsOf } from "../stream.ts";
import type { LiveSignal, LiveTopic } from "../stream.ts";

/** Poll cadence while visible and the SSE stream is not connected. */
export const DEFAULT_POLL_INTERVAL_MS = 2_000;
/** Backstop stretch while visible and SSE is healthy (the existing
 * `usePoll` uses a 4× stretch). */
export const DEFAULT_LIVE_INTERVAL_MS = DEFAULT_POLL_INTERVAL_MS * 4;
/** Slow cadence while the tab is hidden and SSE is down. */
export const DEFAULT_HIDDEN_INTERVAL_MS = 60_000;

export type ResourceStatus = "idle" | "loading" | "ready" | "error";

/** The immutable-per-revision snapshot a React hook reads. Replaced only
 * when the effective state changes, so `useSyncExternalStore` bails out. */
export interface ResourceSnapshot<T> {
  readonly url: string;
  /** Effective data: server data with pending optimistic overlays applied. */
  readonly data: T | null;
  /** Last reconciled server data (304 keeps the same reference). */
  readonly serverData: T | null;
  readonly status: ResourceStatus;
  readonly error: Error | null;
  readonly etag: string | null;
  readonly updatedAt: number | null;
  /** At least one optimistic mutation is overlaid. */
  readonly optimistic: boolean;
  /** Monotonic revision of this entry's snapshots. */
  readonly revision: number;
}

export interface ResourceOptions<T> {
  url: string;
  /** Normalize a raw server answer into the resource model. */
  normalize: (raw: unknown) => T;
  /** SSE topics whose signals invalidate this resource. */
  topics?: readonly LiveTopic[];
  /** Poll interval while visible and SSE is down (default 2000 ms). */
  intervalMs?: number;
  /** Backstop interval while visible and SSE is healthy (default 4×). */
  liveIntervalMs?: number;
  /** Slow interval while hidden and SSE is down (default 60000 ms). */
  hiddenIntervalMs?: number;
  /** Seed value (e.g. from a snapshot cache); a refresh replaces it. */
  initial?: T;
}

export interface ResourceHandle<T> {
  readonly url: string;
  /** Claim the resource for a mounted consumer; the first claim starts an
   * immediate read and the polling loop. The returned function releases. */
  retain: () => void;
  /** Force a read; `fresh` sends `no-cache` and revalidates the ETag. */
  refresh: (options?: { fresh?: boolean }) => Promise<T>;
  /** Current cached snapshot (stable reference until the next change). */
  snapshot: () => ResourceSnapshot<T>;
}

export interface ResourceStoreDeps {
  /** Fetch implementation for the underlying [`Validated`] reader. */
  fetch?: FetchLike;
  /** Inject a preconfigured [`Validated`] (e.g. one with persistence hooks). */
  reader?: Validated;
  now?: () => number;
  setTimer?: (callback: () => void, delayMs: number) => unknown;
  clearTimer?: (handle: unknown) => void;
  /** Initial document visibility (default visible). */
  visible?: boolean;
  /** Initial SSE connection state (default disconnected). */
  sseConnected?: boolean;
  /** Request headers for every read (the auth token). */
  headers?: () => Record<string, string>;
  /** Build the error for a non-ok response. */
  fail?: (status: number, detail: string) => Error;
  /** Default poll interval for resources that do not name one. */
  intervalMs?: number;
}

interface MutationRecord {
  /** Unique internal monotonic token of this record (distinct from the
   * caller-supplied external `id`, which a rollback + retry may reuse). */
  readonly token: number;
  readonly id: string;
  readonly url: string;
  readonly apply: (data: unknown) => unknown;
  readonly createdAt: number;
}

interface Entry {
  readonly url: string;
  readonly normalize: (raw: unknown) => unknown;
  readonly topics: ReadonlySet<LiveTopic>;
  readonly intervalMs: number;
  readonly liveIntervalMs: number;
  readonly hiddenIntervalMs: number;
  refcount: number;
  server: unknown;
  hasServer: boolean;
  etag: string | null;
  updatedAt: number | null;
  status: ResourceStatus;
  error: Error | null;
  mutations: MutationRecord[];
  revision: number;
  snapshot: ResourceSnapshot<unknown>;
  pollTimer: unknown;
  /** Monotonic sequence of reads started for this entry; a read captures
   * its value and is stale once a newer read starts or the store disposes. */
  readSeq: number;
  /** Every currently in-flight read's controller (including reads that were
   * superseded but have not settled yet); dispose aborts all of them. */
  controllers: Set<AbortController>;
}

function defaultFail(status: number, detail: string): Error {
  return new Error(`HTTP ${status}${detail ? `: ${detail}` : ""}`);
}

function isAbortError(error: unknown): boolean {
  return (
    error instanceof DOMException && error.name === "AbortError"
  ) || (error instanceof Error && error.name === "AbortError");
}

/** The registry/store itself. One instance per app (or per test harness). */
export class ResourceStore {
  private readonly entries = new Map<string, Entry>();
  private readonly topicIndex = new Map<LiveTopic, Set<string>>();
  private readonly mutationsById = new Map<string, { entry: Entry; mutation: MutationRecord }>();
  private readonly missingSnapshots = new Map<string, ResourceSnapshot<unknown>>();
  private readonly listeners = new Set<() => void>();
  private readonly reader: Validated;
  private readonly now: () => number;
  private readonly setTimer: (callback: () => void, delayMs: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  private readonly headers: () => Record<string, string>;
  private readonly fail: (status: number, detail: string) => Error;
  private readonly defaultIntervalMs: number;
  private visible: boolean;
  private sseConnected: boolean;
  private mutationSeq = 0;
  private mutationTokenSeq = 0;
  private disposed = false;

  constructor(deps: ResourceStoreDeps = {}) {
    this.reader = deps.reader ?? new Validated(deps.fetch);
    this.now = deps.now ?? (() => Date.now());
    this.setTimer = deps.setTimer ?? ((callback, delayMs) => setTimeout(callback, delayMs));
    this.clearTimer = deps.clearTimer ?? ((handle) => clearTimeout(handle as ReturnType<typeof setTimeout>));
    this.headers = deps.headers ?? (() => ({}));
    this.fail = deps.fail ?? defaultFail;
    this.defaultIntervalMs = deps.intervalMs ?? DEFAULT_POLL_INTERVAL_MS;
    this.visible = deps.visible ?? true;
    this.sseConnected = deps.sseConnected ?? false;
  }

  /** The underlying ETag store (for seeding/persistence composition). */
  get validated(): Validated {
    return this.reader;
  }

  /** Register a resource. Registration is idempotent per URL: the first
   * definition wins (a second registration with the same URL returns the
   * existing handle's typed view). */
  register<T>(options: ResourceOptions<T>): ResourceHandle<T> {
    const existing = this.entries.get(options.url);
    if (existing) {
      return this.handleFor<T>(existing);
    }
    const intervalMs = options.intervalMs ?? this.defaultIntervalMs;
    const entry: Entry = {
      url: options.url,
      normalize: options.normalize as (raw: unknown) => unknown,
      topics: new Set<LiveTopic>(options.topics ?? []),
      intervalMs,
      liveIntervalMs: options.liveIntervalMs ?? intervalMs * 4,
      hiddenIntervalMs: options.hiddenIntervalMs ?? DEFAULT_HIDDEN_INTERVAL_MS,
      refcount: 0,
      server: options.initial ?? null,
      hasServer: options.initial !== undefined,
      etag: null,
      updatedAt: options.initial !== undefined ? this.now() : null,
      status: options.initial !== undefined ? "ready" : "idle",
      error: null,
      mutations: [],
      revision: 0,
      snapshot: null as unknown as ResourceSnapshot<unknown>,
      pollTimer: undefined,
      readSeq: 0,
      controllers: new Set<AbortController>(),
    };
    entry.snapshot = this.buildSnapshot(entry);
    this.entries.set(options.url, entry);
    for (const topic of entry.topics) {
      let urls = this.topicIndex.get(topic);
      if (!urls) {
        urls = new Set<string>();
        this.topicIndex.set(topic, urls);
      }
      urls.add(options.url);
    }
    return this.handleFor<T>(entry);
  }

  private handleFor<T>(entry: Entry): ResourceHandle<T> {
    return {
      url: entry.url,
      retain: () => this.retain(entry.url),
      refresh: (options) => this.refresh<T>(entry.url, options),
      snapshot: () => this.getSnapshot<T>(entry.url),
    };
  }

  /** URLs tagged with a topic (for diagnostics and custom wiring). */
  urlsForTopic(topic: LiveTopic): readonly string[] {
    return [...(this.topicIndex.get(topic) ?? [])];
  }

  /** Subscribe to any snapshot change. Returns the unsubscribe function. */
  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  /** The cached snapshot for a URL; the same object is returned until the
   * entry's effective state actually changes. */
  getSnapshot<T>(url: string): ResourceSnapshot<T> {
    const entry = this.entries.get(url);
    if (entry) return entry.snapshot as ResourceSnapshot<T>;
    let missing = this.missingSnapshots.get(url);
    if (!missing) {
      missing = {
        url,
        data: null,
        serverData: null,
        status: "idle",
        error: null,
        etag: null,
        updatedAt: null,
        optimistic: false,
        revision: 0,
      };
      this.missingSnapshots.set(url, missing);
    }
    return missing as ResourceSnapshot<T>;
  }

  /** Claim a resource for a consumer. */
  retain(url: string): () => void {
    const entry = this.requireEntry(url);
    entry.refcount += 1;
    if (entry.refcount === 1) {
      this.kick(entry, false);
    }
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.release(url);
    };
  }

  /** Release one claim. At zero claims the polling timer stops; held data
   * and ETags remain in the store. */
  release(url: string): void {
    const entry = this.entries.get(url);
    if (!entry) return;
    entry.refcount = Math.max(0, entry.refcount - 1);
    if (entry.refcount === 0) this.clearPollTimer(entry);
  }

  /** Force a read of a registered resource. `fresh` marks the signal so the
   * request sends `Cache-Control: no-cache` (and still sends the ETag). */
  async refresh<T>(url: string, options: { fresh?: boolean } = {}): Promise<T> {
    const entry = this.requireEntry(url);
    await this.readEntry(entry, options.fresh ?? false, false);
    return entry.snapshot.data as T;
  }

  /** Revalidate every active resource tagged with any of `topics`. */
  invalidateTopics(topics: readonly LiveTopic[] | LiveTopic): void {
    const wanted = new Set<LiveTopic>(Array.isArray(topics) ? topics : [topics]);
    const urls = new Set<string>();
    for (const topic of wanted) {
      for (const url of this.topicIndex.get(topic) ?? []) urls.add(url);
    }
    for (const url of urls) {
      const entry = this.entries.get(url);
      if (entry && entry.refcount > 0) this.kick(entry, true);
    }
  }

  /** Feed an SSE `LiveSignal` straight in: its topics are computed by
   * [`topicsOf`](../stream.ts) and the tagged resources revalidate fresh. */
  invalidateSignal(signal: LiveSignal): void {
    this.invalidateTopics(topicsOf(signal));
  }

  /** Document visibility changed. Returning visible triggers an immediate
   * fresh revalidation of every active resource and the fast cadence; hiding
   * reschedules the slow/paused cadence. */
  setVisibility(visible: boolean): void {
    if (this.visible === visible || this.disposed) return;
    this.visible = visible;
    for (const entry of this.activeEntries()) {
      this.clearPollTimer(entry);
      if (visible) this.kick(entry, true);
      else this.schedulePoll(entry);
    }
  }

  /** SSE connection state changed. Both transitions recover with an
   * immediate fresh revalidation (a reconnect may have missed events; a
   * disconnect means polling must take over); the cadence then follows. */
  setSseConnected(connected: boolean): void {
    if (this.sseConnected === connected || this.disposed) return;
    this.sseConnected = connected;
    for (const entry of this.activeEntries()) {
      this.clearPollTimer(entry);
      this.kick(entry, true);
    }
  }

  get isVisible(): boolean {
    return this.visible;
  }

  get isSseConnected(): boolean {
    return this.sseConnected;
  }

  /** Apply an optimistic overlay to a resource's effective data. The mutator
   * receives the current effective data (server plus earlier overlays).
   * Returns the mutation id for [`commitMutation`] /
   * [`rollbackMutation`]. An identity mutator records the mutation but does
   * not notify, keeping snapshot stability. */
  applyOptimistic<T>(url: string, apply: (data: T) => T, options: { id?: string } = {}): string {
    const entry = this.requireEntry(url);
    if (!entry.hasServer) {
      throw new Error(`ResourceStore: cannot apply an optimistic update before the first read of ${url}`);
    }
    const id = options.id ?? `opt-${(this.mutationSeq += 1)}-${this.now()}`;
    if (this.mutationsById.has(id)) throw new Error(`ResourceStore: duplicate optimistic mutation id ${id}`);
    const mutation: MutationRecord = {
      token: (this.mutationTokenSeq += 1),
      id,
      url,
      apply: apply as (data: unknown) => unknown,
      createdAt: this.now(),
    };
    entry.mutations.push(mutation);
    this.mutationsById.set(id, { entry, mutation });
    // The overlay set is itself observable snapshot state (`optimistic` and
    // `revision`), so every apply publishes even when the mutator returns the
    // same data reference; the `data` field stays referentially stable for an
    // identity mutator and consumers memoizing on it do not see new data.
    this.bump(entry);
    return id;
  }

  /** Reconcile a mutation with the server: a fresh `no-cache` revalidation
   * runs, and on success the server answer replaces the overlay (the
   * mutation is removed in the same snapshot update). On failure the
   * overlay stays and the error is surfaced; the promise rejects so the
   * caller can retry or roll back.
   *
   * The commit captures the exact pending record (its monotonic token) at
   * start. When the read settles it removes that record only if the SAME
   * record is still pending: if the update was rolled back mid-flight and
   * the caller retried with the same external `id`, the retry is a new
   * record with a new token and the stale commit must not delete its
   * overlay or its `mutationsById` entry. The quiet read still folded new
   * server truth, so one snapshot is published to recompose any surviving
   * overlays over it. */
  async commitMutation(id: string): Promise<void> {
    const record = this.mutationsById.get(id);
    if (!record) throw new Error(`ResourceStore: unknown optimistic mutation ${id}`);
    const { entry, mutation: committed } = record;
    try {
      await this.readEntry(entry, true, true);
    } catch (error) {
      this.bump(entry);
      throw error;
    }
    const stillPending = entry.mutations.some((candidate) => candidate.token === committed.token);
    if (stillPending) {
      entry.mutations = entry.mutations.filter((candidate) => candidate.token !== committed.token);
      if (this.mutationsById.get(id)?.mutation.token === committed.token) {
        this.mutationsById.delete(id);
      }
    }
    this.bump(entry);
  }

  /** Drop one optimistic overlay immediately; effective data returns toward
   * the server value. Unknown ids are a no-op (rollback is idempotent). The
   * snapshot always republishes because the overlay set (and its
   * `optimistic` flag) changed. The exact record token is removed so a
   * same-id retry created after this rollback is never touched by a stale
   * commit. */
  rollbackMutation(id: string): void {
    const record = this.mutationsById.get(id);
    if (!record) return;
    const { entry, mutation } = record;
    entry.mutations = entry.mutations.filter((candidate) => candidate.token !== mutation.token);
    this.mutationsById.delete(id);
    this.bump(entry);
  }

  /** Drop every pending overlay for one URL (or every URL when omitted). */
  rollbackAll(url?: string): void {
    for (const entry of this.entries.values()) {
      if (url !== undefined && entry.url !== url) continue;
      if (entry.mutations.length === 0) continue;
      for (const mutation of entry.mutations) this.mutationsById.delete(mutation.id);
      entry.mutations = [];
      this.bump(entry);
    }
  }

  /** Stop every timer and abort every in-flight read controller (including
   * superseded reads that have not settled); the store can no longer
   * schedule work or publish snapshots. Subscriptions are dropped. */
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const entry of this.entries.values()) {
      this.clearPollTimer(entry);
      for (const controller of entry.controllers) controller.abort();
      entry.controllers.clear();
    }
    this.listeners.clear();
  }

  // ---- internals -------------------------------------------------------

  private requireEntry(url: string): Entry {
    const entry = this.entries.get(url);
    if (!entry) throw new Error(`ResourceStore: unregistered resource ${url}`);
    return entry;
  }

  private activeEntries(): Entry[] {
    return [...this.entries.values()].filter((entry) => entry.refcount > 0);
  }

  private effectiveData(entry: Entry): unknown {
    let data = entry.server;
    for (const mutation of entry.mutations) data = mutation.apply(data);
    return data;
  }

  private buildSnapshot(entry: Entry): ResourceSnapshot<unknown> {
    return {
      url: entry.url,
      data: this.effectiveData(entry),
      serverData: entry.hasServer ? entry.server : null,
      status: entry.status,
      error: entry.error,
      etag: entry.etag,
      updatedAt: entry.updatedAt,
      optimistic: entry.mutations.length > 0,
      revision: entry.revision,
    };
  }

  private bump(entry: Entry): void {
    entry.revision += 1;
    entry.snapshot = this.buildSnapshot(entry);
    for (const listener of [...this.listeners]) listener();
  }

  private pollDelay(entry: Entry): number | null {
    if (!this.visible) {
      // Hidden: the SSE stream is the freshest signal; with it healthy the
      // poll loop pauses entirely.
      return this.sseConnected ? null : entry.hiddenIntervalMs;
    }
    return this.sseConnected ? entry.liveIntervalMs : entry.intervalMs;
  }

  private clearPollTimer(entry: Entry): void {
    if (entry.pollTimer !== undefined) {
      this.clearTimer(entry.pollTimer);
      entry.pollTimer = undefined;
    }
  }

  private schedulePoll(entry: Entry): void {
    this.clearPollTimer(entry);
    if (this.disposed || entry.refcount <= 0) return;
    const delay = this.pollDelay(entry);
    if (delay === null) return;
    entry.pollTimer = this.setTimer(() => {
      entry.pollTimer = undefined;
      void this.pollTick(entry);
    }, delay);
  }

  private async pollTick(entry: Entry): Promise<void> {
    if (this.disposed || entry.refcount <= 0) return;
    try {
      await this.readEntry(entry, false, false);
    } catch {
      // The error is recorded on the snapshot; the loop keeps going.
    }
    if (!this.disposed && entry.refcount > 0 && entry.pollTimer === undefined) {
      this.schedulePoll(entry);
    }
  }

  /** Immediate read for a retain, visibility/SSE transition or topic
   * invalidation; the polling loop is rescheduled when the read settles. */
  private kick(entry: Entry, fresh: boolean): void {
    if (this.disposed || entry.refcount <= 0) return;
    if (!entry.hasServer && entry.status !== "loading") {
      entry.status = "loading";
      this.bump(entry);
    }
    void this.readEntry(entry, fresh, false)
      .catch(() => undefined)
      .finally(() => {
        if (!this.disposed && entry.refcount > 0 && entry.pollTimer === undefined) {
          this.schedulePoll(entry);
        }
      });
  }

  /** Perform one validated read and fold the result into the entry. `quiet`
   * suppresses snapshot notifications (used by commit's atomic reconcile).
   *
   * Overlapping reads are ordered by a per-entry monotonic sequence token:
   * each read captures `seq` at start, a newer read supersedes older ones
   * (their controllers are aborted), and [`Validated.read`] receives
   * `isCurrent` so a stale read fails BEFORE touching the shared ETag/kept
   * map. The fold below re-checks the token (and `disposed`) after the
   * await as a second guard for fetch implementations that ignore abort.
   * Superseded/disposed reads settle silently and never restore stale
   * data, ETags or errors. */
  private async readEntry(entry: Entry, fresh: boolean, quiet: boolean): Promise<unknown> {
    if (this.disposed) return entry.server;
    const seq = (entry.readSeq += 1);
    const controller = new AbortController();
    entry.controllers.add(controller);
    // Supersede every earlier read still in flight for this entry. Their
    // sequence is stale and aborting the signal makes real fetches fail
    // fast; the seq guard protects the fold regardless.
    for (const prior of entry.controllers) {
      if (prior !== controller) prior.abort();
    }
    const isCurrent = (): boolean => !this.disposed && entry.readSeq === seq;
    const signal = fresh ? markFresh(controller.signal) : controller.signal;
    try {
      const data = await this.reader.read(entry.url, entry.normalize, {
        signal,
        headers: this.headers(),
        fail: this.fail,
        isCurrent,
      });
      if (!isCurrent()) return data;
      const etag = this.reader.etagOf(entry.url);
      const dataChanged = !entry.hasServer || !Object.is(entry.server, data);
      const errorChanged = entry.error !== null;
      entry.server = data;
      entry.hasServer = true;
      entry.etag = etag;
      entry.updatedAt = this.now();
      entry.error = null;
      entry.status = "ready";
      if (!quiet && (dataChanged || errorChanged)) this.bump(entry);
      return data;
    } catch (error) {
      if (!isCurrent() || controller.signal.aborted || isAbortError(error)) {
        // A superseded or disposed read: leave the entry (and the reader's
        // ETag map, which Validated already guarded) untouched.
        return entry.server;
      }
      const nextError = error instanceof Error ? error : new Error(String(error));
      const messageChanged = entry.error?.message !== nextError.message;
      entry.error = nextError;
      entry.status = entry.hasServer ? "ready" : "error";
      if (!quiet && messageChanged) this.bump(entry);
      throw nextError;
    } finally {
      entry.controllers.delete(controller);
    }
  }
}
