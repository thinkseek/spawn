// Standalone local-first reactive resource store (zero imports outside framework/).
// Provides ref-counted URL/loader registry, bounded LRU, visibility/SSE-aware polling,
// optimistic overlays with server reconciliation, and sign-out suspension epochs.

export interface ResourceReadOptions {
  readonly signal: AbortSignal;
  readonly headers: Record<string, string>;
  readonly fail: (status: number, detail: string) => Error;
  readonly isCurrent?: () => boolean;
}

export interface ResourceReader {
  read<T>(url: string, normalize: (raw: unknown) => T, options: ResourceReadOptions): Promise<T>;
  etagOf(url: string): string | null;
}

export type FreshSignalMarker = (signal: AbortSignal) => AbortSignal;
export type TopicResolver<TSignal, TTopic extends string = string> = (
  signal: TSignal,
) => readonly TTopic[];
export type StoreFetch = (url: string, init: RequestInit) => Promise<Response>;

const abortError = (): DOMException => new DOMException("The operation was aborted.", "AbortError");

export const DEFAULT_POLL_INTERVAL_MS = 2_000;
export const DEFAULT_LIVE_INTERVAL_MS = DEFAULT_POLL_INTERVAL_MS * 4;
export const DEFAULT_HIDDEN_INTERVAL_MS = 60_000;
export const LIVE_STRETCH = 4;
export const CHECKED_AT_INTERVAL_MS = 30_000;

export function pollStoreKey(key: string): string {
  return `poll:${key}`;
}

export type ResourceFreshness =
  | { readonly kind: "pending" }
  | { readonly kind: "live_fresh"; readonly confirmedAtMs: number }
  | { readonly kind: "stale_cached"; readonly lastConfirmedAtMs: number | null }
  | {
      readonly kind: "subscription_failed";
      readonly reason: string;
      readonly lastConfirmedAtMs: number | null;
    };

const PENDING_FRESHNESS: ResourceFreshness = { kind: "pending" };

export function nextFreshness(
  previous: ResourceFreshness | null,
  read: { hasData: boolean; dataChanged: boolean; error: string | null; updatedAt: number | null },
): ResourceFreshness {
  if (read.error !== null) {
    return previous?.kind === "subscription_failed" &&
      previous.reason === read.error &&
      previous.lastConfirmedAtMs === read.updatedAt
      ? previous
      : { kind: "subscription_failed", reason: read.error, lastConfirmedAtMs: read.updatedAt };
  }
  if (read.updatedAt !== null) {
    return previous?.kind === "live_fresh" && !read.dataChanged
      ? previous
      : { kind: "live_fresh", confirmedAtMs: read.updatedAt };
  }
  if (read.hasData)
    return previous?.kind === "stale_cached"
      ? previous
      : { kind: "stale_cached", lastConfirmedAtMs: null };
  return previous?.kind === "pending" ? previous : PENDING_FRESHNESS;
}

export function resolveSseIntervalMs(
  intervalMs: number,
  hasLiveTopics: boolean,
  keepInterval: boolean,
): number {
  return hasLiveTopics && !keepInterval ? intervalMs * LIVE_STRETCH : intervalMs;
}

export interface CheckedAtDecision {
  checked: boolean;
  updatedAt: number | null;
  lastUpdatedAt: number | null;
  dataChanged: boolean;
  lastCheckedAt: number | null;
}

export function nextCheckedAt(d: CheckedAtDecision): number | null {
  if (!d.checked) return null;
  if (d.updatedAt === null || d.updatedAt === d.lastUpdatedAt) return d.lastCheckedAt;
  if (
    d.lastCheckedAt === null ||
    d.dataChanged ||
    d.updatedAt - d.lastCheckedAt >= CHECKED_AT_INTERVAL_MS
  )
    return d.updatedAt;
  return d.lastCheckedAt;
}

export type ResourceStatus = "idle" | "loading" | "ready" | "error";

export interface ResourceSnapshot<T> {
  readonly url: string;
  readonly data: T | null;
  readonly serverData: T | null;
  readonly status: ResourceStatus;
  readonly error: Error | null;
  readonly etag: string | null;
  readonly updatedAt: number | null;
  readonly optimistic: boolean;
  readonly revision: number;
}

export interface ResourceCadence<TTopic extends string = string> {
  topics?: readonly TTopic[];
  pinned?: boolean;
  intervalMs?: number;
  liveIntervalMs?: number;
  hiddenIntervalMs?: number;
}

export interface ResourceUrlSpec<T, TTopic extends string = string>
  extends ResourceCadence<TTopic> {
  url: string;
  normalize: (raw: unknown) => T;
  load?: undefined;
  initial?: T;
}

export interface ResourceLoadSpec<T, TTopic extends string = string>
  extends ResourceCadence<TTopic> {
  key: string;
  load: (signal: AbortSignal) => Promise<T>;
  url?: undefined;
  normalize?: undefined;
  initial?: () => T | null;
}

export type ResourceSpec<T, TTopic extends string = string> =
  | ResourceUrlSpec<T, TTopic>
  | ResourceLoadSpec<T, TTopic>;

export function resourceSpecKey<T, TTopic extends string>(spec: ResourceSpec<T, TTopic>): string {
  return typeof spec.load === "function" ? spec.key : spec.url;
}

export interface ResourceHandle<T> {
  readonly url: string;
  retain: () => void;
  refresh: (options?: { fresh?: boolean }) => Promise<T>;
  snapshot: () => ResourceSnapshot<T>;
}

export interface ResourceStoreDeps<TSignal = unknown, TTopic extends string = string> {
  reader?: ResourceReader;
  markFresh?: FreshSignalMarker;
  resolveTopics?: TopicResolver<TSignal, TTopic>;
  maxEntries?: number;
  now?: () => number;
  setTimer?: (callback: () => void, delayMs: number) => unknown;
  clearTimer?: (handle: unknown) => void;
  visible?: boolean;
  sseConnected?: boolean;
  headers?: () => Record<string, string>;
  fail?: (status: number, detail: string) => Error;
  intervalMs?: number;
  minInvalidationGapMs?: number;
}

interface MutationRecord {
  readonly token: number;
  readonly id: string;
  readonly url: string;
  readonly apply: (data: unknown) => unknown;
  readonly createdAt: number;
}

type ReadOutcome<T> =
  | { kind: "ok"; data: T | null }
  | { kind: "disposed" }
  | { kind: "suspended" }
  | { kind: "superseded" };

interface ActiveRead {
  readonly seq: number;
  readonly fresh: boolean;
  promise: Promise<ReadOutcome<unknown>>;
}

interface Entry<TTopic extends string = string> {
  readonly url: string;
  normalize: (raw: unknown) => unknown;
  load: ((signal: AbortSignal) => Promise<unknown>) | null;
  topics: Set<TTopic>;
  intervalMs: number;
  liveIntervalMs: number;
  hiddenIntervalMs: number;
  refcount: number;
  claimEpoch: number;
  lastUsed: number;
  readonly pinned: boolean;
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
  readSeq: number;
  controllers: Set<AbortController>;
  activeRead: ActiveRead | null;
  pendingInvalidation: boolean;
  lastInvalidationAt: number | null;
  invalidationTimer: unknown;
}

const defaultFail = (status: number, detail: string): Error =>
  new Error(`HTTP ${status}${detail ? `: ${detail}` : ""}`);
const isAbortError = (e: unknown): boolean =>
  (e instanceof DOMException && e.name === "AbortError") ||
  (e instanceof Error && e.name === "AbortError");

export class ResourceStore<TSignal = unknown, TTopic extends string = string> {
  private readonly entries = new Map<string, Entry<TTopic>>();
  private readonly topicIndex = new Map<TTopic, Set<string>>();
  private readonly mutationsById = new Map<
    string,
    { entry: Entry<TTopic>; mutation: MutationRecord }
  >();
  private readonly missingSnapshots = new Map<string, ResourceSnapshot<unknown>>();
  private readonly listeners = new Set<() => void>();
  private readonly reader: ResourceReader | null;
  private readonly markFreshMarker: FreshSignalMarker;
  private readonly resolveTopicsFn: TopicResolver<TSignal, TTopic>;
  private readonly maxEntries: number | null;
  private readonly now: () => number;
  private readonly setTimer: (callback: () => void, delayMs: number) => unknown;
  private readonly clearTimer: (handle: unknown) => void;
  private readonly headers: () => Record<string, string>;
  private readonly fail: (status: number, detail: string) => Error;
  private readonly defaultIntervalMs: number;
  private readonly minInvalidationGapMs: number;
  private visible: boolean;
  private sseConnected: boolean;
  private mutationSeq = 0;
  private mutationTokenSeq = 0;
  private disposed = false;
  private suspended = false;
  private _resetCount = 0;

  get resetCount(): number {
    return this._resetCount;
  }

  constructor(deps: ResourceStoreDeps<TSignal, TTopic> = {}) {
    this.reader = deps.reader ?? null;
    this.markFreshMarker = deps.markFresh ?? ((s) => s);
    this.resolveTopicsFn = deps.resolveTopics ?? (() => []);
    this.maxEntries = deps.maxEntries && deps.maxEntries > 0 ? Math.floor(deps.maxEntries) : null;
    this.now = deps.now ?? (() => Date.now());
    this.setTimer = deps.setTimer ?? ((cb, ms) => setTimeout(cb, ms));
    this.clearTimer = deps.clearTimer ?? ((h) => clearTimeout(h as ReturnType<typeof setTimeout>));
    this.headers = deps.headers ?? (() => ({}));
    this.fail = deps.fail ?? defaultFail;
    this.defaultIntervalMs = deps.intervalMs ?? DEFAULT_POLL_INTERVAL_MS;
    this.minInvalidationGapMs =
      deps.minInvalidationGapMs && deps.minInvalidationGapMs > 0
        ? Math.floor(deps.minInvalidationGapMs)
        : 0;
    this.visible = deps.visible ?? true;
    this.sseConnected = deps.sseConnected ?? false;
  }

  get validated(): ResourceReader {
    if (!this.reader) throw new Error("ResourceStore: no reader configured");
    return this.reader;
  }

  has(url: string): boolean {
    return this.entries.has(url);
  }

  register<T>(spec: ResourceSpec<T, TTopic>): ResourceHandle<T> {
    const key = resourceSpecKey(spec);
    const existing = this.entries.get(key);
    const isLoad = typeof spec.load === "function";
    if (existing) {
      const existingIsLoad = existing.load !== null;
      if (existingIsLoad !== isLoad) {
        throw new Error(
          `ResourceStore: key ${key} is already registered with a ${existingIsLoad ? "custom-load" : "url"} source; switching it to a ${isLoad ? "custom-load" : "url"} source is not allowed`,
        );
      }
      this.applySpecUpdate(existing, spec);
      return this.handleFor<T>(existing);
    }

    const intervalMs = spec.intervalMs ?? this.defaultIntervalMs;
    let seed: unknown = null;
    let hasSeed = false;
    if (isLoad) {
      const thunk = (spec as ResourceLoadSpec<T, TTopic>).initial;
      if (!this.suspended && typeof thunk === "function") {
        const hydrated = thunk();
        if (hydrated !== null && hydrated !== undefined) {
          seed = hydrated;
          hasSeed = true;
        }
      }
    } else {
      const seedValue = (spec as ResourceUrlSpec<T, TTopic>).initial;
      if (seedValue !== undefined) {
        seed = seedValue;
        hasSeed = true;
      }
    }

    const entry: Entry<TTopic> = {
      url: key,
      normalize: isLoad
        ? (raw: unknown) => raw
        : ((spec as ResourceUrlSpec<T, TTopic>).normalize as (raw: unknown) => unknown),
      load: isLoad ? (spec.load as (signal: AbortSignal) => Promise<unknown>) : null,
      topics: new Set<TTopic>(spec.topics ?? []),
      intervalMs,
      liveIntervalMs: spec.liveIntervalMs ?? intervalMs * 4,
      hiddenIntervalMs: spec.hiddenIntervalMs ?? DEFAULT_HIDDEN_INTERVAL_MS,
      refcount: 0,
      claimEpoch: 0,
      lastUsed: this.now(),
      pinned: spec.pinned ?? false,
      server: isLoad ? (hasSeed ? seed : undefined) : seed,
      hasServer: !isLoad && hasSeed,
      etag: null,
      updatedAt: !isLoad && hasSeed ? this.now() : null,
      status: !isLoad && hasSeed ? "ready" : "idle",
      error: null,
      mutations: [],
      revision: 0,
      snapshot: null as unknown as ResourceSnapshot<unknown>,
      pollTimer: undefined,
      readSeq: 0,
      controllers: new Set(),
      activeRead: null,
      pendingInvalidation: false,
      lastInvalidationAt: null,
      invalidationTimer: undefined,
    };
    entry.snapshot = this.buildSnapshot(entry);
    this.entries.set(key, entry);
    this.indexTopics(entry.url, entry.topics);
    this.enforceCapacity(key);
    return this.handleFor<T>(entry);
  }

  private indexTopics(url: string, topics: ReadonlySet<TTopic>): void {
    for (const topic of topics) {
      let urls = this.topicIndex.get(topic);
      if (!urls) {
        urls = new Set();
        this.topicIndex.set(topic, urls);
      }
      urls.add(url);
    }
  }

  private applySpecUpdate<T>(entry: Entry<TTopic>, spec: ResourceSpec<T, TTopic>): void {
    const isLoad = typeof spec.load === "function";
    entry.load = isLoad ? (spec.load as (signal: AbortSignal) => Promise<unknown>) : null;
    if (!isLoad)
      entry.normalize = (spec as ResourceUrlSpec<T, TTopic>).normalize as (raw: unknown) => unknown;
    const nextTopics = new Set<TTopic>(spec.topics ?? []);
    for (const t of [...entry.topics]) {
      if (nextTopics.has(t)) continue;
      const urls = this.topicIndex.get(t);
      urls?.delete(entry.url);
      if (urls?.size === 0) this.topicIndex.delete(t);
      entry.topics.delete(t);
    }
    const added = new Set<TTopic>();
    for (const t of nextTopics) {
      if (!entry.topics.has(t)) {
        entry.topics.add(t);
        added.add(t);
      }
    }
    if (added.size > 0) this.indexTopics(entry.url, added);
    const nextInterval = spec.intervalMs ?? this.defaultIntervalMs;
    const nextLive = spec.liveIntervalMs ?? nextInterval * 4;
    const nextHidden = spec.hiddenIntervalMs ?? DEFAULT_HIDDEN_INTERVAL_MS;
    const changed =
      entry.intervalMs !== nextInterval ||
      entry.liveIntervalMs !== nextLive ||
      entry.hiddenIntervalMs !== nextHidden;
    entry.intervalMs = nextInterval;
    entry.liveIntervalMs = nextLive;
    entry.hiddenIntervalMs = nextHidden;
    if (
      changed &&
      !this.suspended &&
      !this.disposed &&
      entry.refcount > 0 &&
      entry.pollTimer !== undefined
    ) {
      this.clearPollTimer(entry);
      this.schedulePoll(entry);
    }
  }

  private handleFor<T>(entry: Entry<TTopic>): ResourceHandle<T> {
    return {
      url: entry.url,
      retain: () => this.retain(entry.url),
      refresh: (options) => this.refresh<T>(entry.url, options),
      snapshot: () => this.getSnapshot<T>(entry.url),
    };
  }

  urlsForTopic(topic: TTopic): readonly string[] {
    return [...(this.topicIndex.get(topic) ?? [])];
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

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

  retain(url: string): () => void {
    const entry = this.requireEntry(url);
    const prevTotal = this.totalRefcount();
    entry.refcount += 1;
    entry.lastUsed = this.now();
    if (this.suspended && prevTotal === 0) this.suspended = false;
    if (entry.refcount === 1) this.kick(entry, false);
    let released = false;
    return () => {
      if (released) return;
      released = true;
      this.release(url);
    };
  }

  release(url: string): void {
    const entry = this.entries.get(url);
    if (!entry) return;
    entry.refcount = Math.max(0, entry.refcount - 1);
    if (entry.refcount === 0) {
      entry.claimEpoch += 1;
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      for (const c of entry.controllers) c.abort();
      entry.controllers.clear();
      this.enforceCapacity();
    }
  }

  async refresh<T>(url: string, options: { fresh?: boolean } = {}): Promise<T> {
    const entry = this.requireEntry(url);
    if (this.suspended) return entry.snapshot.data as T;
    try {
      await this.readEntryOutcome<T>(entry, { fresh: options.fresh ?? false, quiet: false });
    } finally {
      this.rearmPollIfIdle(entry);
    }
    return entry.snapshot.data as T;
  }

  invalidateTopics(topics: readonly TTopic[] | TTopic): void {
    const urls = new Set<string>();
    for (const topic of Array.isArray(topics) ? topics : [topics]) {
      for (const url of this.topicIndex.get(topic) ?? []) urls.add(url);
    }
    for (const url of urls) {
      const entry = this.entries.get(url);
      if (entry) this.invalidateEntry(entry);
    }
  }

  private clearInvalidationTimer(entry: Entry<TTopic>): void {
    if (entry.invalidationTimer !== undefined) {
      this.clearTimer(entry.invalidationTimer);
      entry.invalidationTimer = undefined;
    }
  }

  private fireInvalidation(entry: Entry<TTopic>): void {
    this.clearInvalidationTimer(entry);
    entry.lastInvalidationAt = this.now();
    this.kick(entry, true);
  }

  private invalidateEntry(entry: Entry<TTopic>): void {
    if (this.disposed || this.suspended || entry.refcount <= 0 || !this.visible) return;
    if (entry.activeRead?.fresh) {
      entry.pendingInvalidation = true;
      return;
    }
    const gap = this.minInvalidationGapMs;
    if (gap > 0 && entry.lastInvalidationAt !== null) {
      const elapsed = this.now() - entry.lastInvalidationAt;
      if (elapsed < gap) {
        if (entry.invalidationTimer === undefined) {
          entry.invalidationTimer = this.setTimer(() => {
            entry.invalidationTimer = undefined;
            if (!this.disposed && !this.suspended && this.visible && entry.refcount > 0)
              this.invalidateEntry(entry);
          }, gap - elapsed);
        }
        return;
      }
    }
    this.fireInvalidation(entry);
  }

  invalidateSignal(signal: TSignal): void {
    this.invalidateTopics(this.resolveTopicsFn(signal));
  }

  setVisibility(visible: boolean): void {
    if (this.disposed) return;
    const changed = this.visible !== visible;
    this.visible = visible;
    if (this.suspended || !changed) return;
    for (const entry of this.activeEntries()) {
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      if (visible) this.kick(entry, true);
      else this.schedulePoll(entry);
    }
  }

  setSseConnected(connected: boolean, options?: { kick?: boolean }): void {
    if (this.disposed) return;
    const changed = this.sseConnected !== connected;
    this.sseConnected = connected;
    if (this.suspended || options?.kick === false || !changed) return;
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

  get isSuspended(): boolean {
    return this.suspended;
  }

  configureCadence(
    url: string,
    cadence: { intervalMs?: number; liveIntervalMs?: number; hiddenIntervalMs?: number },
  ): void {
    const entry = this.entries.get(url);
    if (!entry || this.disposed) return;
    if (cadence.intervalMs !== undefined) entry.intervalMs = cadence.intervalMs;
    if (cadence.liveIntervalMs !== undefined) entry.liveIntervalMs = cadence.liveIntervalMs;
    if (cadence.hiddenIntervalMs !== undefined) entry.hiddenIntervalMs = cadence.hiddenIntervalMs;
    if (!this.suspended && entry.refcount > 0 && entry.pollTimer !== undefined) {
      this.clearPollTimer(entry);
      this.schedulePoll(entry);
    }
  }

  applyOptimistic<T>(url: string, apply: (data: T) => T, options: { id?: string } = {}): string {
    const entry = this.requireEntry(url);
    if (!entry.hasServer)
      throw new Error(
        `ResourceStore: cannot apply an optimistic update before the first read of ${url}`,
      );
    const id = options.id ?? `opt-${(this.mutationSeq += 1)}-${this.now()}`;
    if (this.mutationsById.has(id))
      throw new Error(`ResourceStore: duplicate optimistic mutation id ${id}`);
    const mutation: MutationRecord = {
      token: (this.mutationTokenSeq += 1),
      id,
      url,
      apply: apply as (data: unknown) => unknown,
      createdAt: this.now(),
    };
    entry.mutations.push(mutation);
    this.mutationsById.set(id, { entry, mutation });
    this.bump(entry);
    return id;
  }

  async commitMutation(id: string): Promise<void> {
    const record = this.mutationsById.get(id);
    if (!record) {
      if (this.disposed || this.suspended) throw abortError();
      throw new Error(`ResourceStore: unknown optimistic mutation ${id}`);
    }
    const { entry, mutation: committed } = record;
    const startClaimEpoch = entry.claimEpoch;
    const releasedOrReplaced = () =>
      this.disposed ||
      this.suspended ||
      entry.refcount === 0 ||
      entry.claimEpoch !== startClaimEpoch ||
      this.entries.get(entry.url) !== entry;

    if (this.disposed || this.suspended || entry.refcount <= 0) throw abortError();

    const runFreshQuiet = async () => {
      try {
        return await this.readEntryOutcome(entry, { fresh: true, quiet: true });
      } catch (error) {
        if (releasedOrReplaced()) throw abortError();
        if (!this.disposed) this.bump(entry);
        throw error;
      }
    };

    try {
      let outcome = await runFreshQuiet();
      for (let steps = 1; ; steps += 1) {
        if (steps > 16)
          throw new Error("ResourceStore: commit reconciliation was superseded too many times");
        if (outcome.kind === "ok") {
          if (releasedOrReplaced()) throw abortError();
          if (entry.mutations.some((m) => m.token === committed.token)) {
            entry.mutations = entry.mutations.filter((m) => m.token !== committed.token);
            if (this.mutationsById.get(id)?.mutation.token === committed.token)
              this.mutationsById.delete(id);
          }
          this.bump(entry);
          return;
        }
        if (outcome.kind === "disposed" || outcome.kind === "suspended" || releasedOrReplaced())
          throw abortError();
        if (!entry.mutations.some((m) => m.token === committed.token)) return;
        const active = entry.activeRead;
        if (active?.fresh) {
          try {
            outcome = await active.promise;
          } catch (error) {
            if (releasedOrReplaced()) throw abortError();
            throw error;
          }
          continue;
        }
        outcome = await runFreshQuiet();
      }
    } finally {
      this.rearmPollIfIdle(entry);
    }
  }

  rollbackMutation(id: string): void {
    const record = this.mutationsById.get(id);
    if (!record) return;
    record.entry.mutations = record.entry.mutations.filter(
      (m) => m.token !== record.mutation.token,
    );
    this.mutationsById.delete(id);
    this.bump(record.entry);
  }

  rollbackAll(url?: string): void {
    for (const entry of this.entries.values()) {
      if ((url !== undefined && entry.url !== url) || entry.mutations.length === 0) continue;
      for (const m of entry.mutations) this.mutationsById.delete(m.id);
      entry.mutations = [];
      this.bump(entry);
    }
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const entry of this.entries.values()) {
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      entry.pendingInvalidation = false;
      for (const c of entry.controllers) c.abort();
      entry.controllers.clear();
    }
    this.listeners.clear();
  }

  resetData(options?: { revalidate?: boolean }): void {
    const revalidate = options?.revalidate ?? true;
    this._resetCount += 1;
    this.suspended = !revalidate;
    for (const entry of this.entries.values()) {
      const hadPaintSeed = entry.load !== null && !entry.hasServer && entry.server !== undefined;
      const changed =
        entry.hasServer ||
        entry.error !== null ||
        entry.status !== "idle" ||
        entry.etag !== null ||
        entry.updatedAt !== null ||
        entry.mutations.length > 0 ||
        hadPaintSeed;

      entry.readSeq += 1;
      for (const c of entry.controllers) c.abort();
      entry.controllers.clear();
      entry.activeRead = null;
      entry.pendingInvalidation = false;
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      entry.lastInvalidationAt = null;
      for (const m of entry.mutations) this.mutationsById.delete(m.id);
      entry.mutations = [];
      entry.server = undefined;
      entry.hasServer = false;
      entry.etag = null;
      entry.updatedAt = null;
      entry.error = null;
      entry.status = "idle";
      if (changed) this.bump(entry);

      if (revalidate && entry.refcount > 0) {
        entry.pollTimer = this.setTimer(() => {
          entry.pollTimer = undefined;
          if (!this.disposed && !this.suspended && entry.refcount > 0) this.kick(entry, true);
        }, 0);
      }
    }
    this.notifyListeners();
  }

  private notifyListeners(): void {
    for (const l of [...this.listeners]) l();
  }

  resume(): void {
    if (this.disposed || !this.suspended) return;
    this.suspended = false;
    for (const entry of this.entries.values()) if (entry.refcount > 0) this.kick(entry, true);
  }

  private requireEntry(url: string): Entry<TTopic> {
    const entry = this.entries.get(url);
    if (!entry) throw new Error(`ResourceStore: unregistered resource ${url}`);
    return entry;
  }

  private activeEntries(): Entry<TTopic>[] {
    return [...this.entries.values()].filter((e) => e.refcount > 0);
  }

  private totalRefcount(): number {
    let total = 0;
    for (const e of this.entries.values()) total += e.refcount;
    return total;
  }

  private effectiveData(entry: Entry<TTopic>): unknown {
    let data: unknown = entry.server ?? null;
    for (const m of entry.mutations) data = m.apply(data);
    return data;
  }

  private buildSnapshot(entry: Entry<TTopic>): ResourceSnapshot<unknown> {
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

  private bump(entry: Entry<TTopic>): void {
    entry.revision += 1;
    entry.snapshot = this.buildSnapshot(entry);
    this.notifyListeners();
  }

  private pollDelay(entry: Entry<TTopic>): number | null {
    if (!this.visible) return this.sseConnected ? null : entry.hiddenIntervalMs;
    return this.sseConnected ? entry.liveIntervalMs : entry.intervalMs;
  }

  private clearPollTimer(entry: Entry<TTopic>): void {
    if (entry.pollTimer !== undefined) {
      this.clearTimer(entry.pollTimer);
      entry.pollTimer = undefined;
    }
  }

  private schedulePoll(entry: Entry<TTopic>): void {
    this.clearPollTimer(entry);
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    const delay = this.pollDelay(entry);
    if (delay === null) return;
    entry.pollTimer = this.setTimer(() => {
      entry.pollTimer = undefined;
      void this.pollTick(entry);
    }, delay);
  }

  private rearmPollIfIdle(entry: Entry<TTopic>): void {
    if (
      this.disposed ||
      this.suspended ||
      entry.refcount <= 0 ||
      entry.pollTimer !== undefined ||
      entry.activeRead !== null ||
      entry.pendingInvalidation
    ) {
      return;
    }
    this.schedulePoll(entry);
  }

  private enforceCapacity(protectedKey?: string): void {
    const cap = this.maxEntries;
    if (cap === null) return;
    while (this.entries.size > cap) {
      let victim: Entry<TTopic> | null = null;
      for (const c of this.entries.values()) {
        if (c.url === protectedKey || c.refcount !== 0 || c.pinned) continue;
        if (!victim || c.lastUsed < victim.lastUsed) victim = c;
      }
      if (!victim) break;
      this.evictEntry(victim);
    }
  }

  private evictEntry(entry: Entry<TTopic>): void {
    this.clearPollTimer(entry);
    this.clearInvalidationTimer(entry);
    entry.pendingInvalidation = false;
    entry.readSeq += 1;
    for (const c of entry.controllers) c.abort();
    entry.controllers.clear();
    entry.activeRead = null;
    for (const m of entry.mutations) this.mutationsById.delete(m.id);
    entry.mutations = [];
    for (const [t, urls] of this.topicIndex) {
      urls.delete(entry.url);
      if (urls.size === 0) this.topicIndex.delete(t);
    }
    this.entries.delete(entry.url);
  }

  private async pollTick(entry: Entry<TTopic>): Promise<void> {
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    if (entry.activeRead !== null) {
      if (!this.disposed && !this.suspended && entry.refcount > 0 && entry.pollTimer === undefined)
        this.schedulePoll(entry);
      return;
    }
    let outcome: ReadOutcome<unknown> | null = null;
    try {
      outcome = await this.readEntryOutcome(entry, { fresh: false, quiet: false });
    } catch {
      /* recorded on snapshot */
    }
    if (outcome === null || outcome.kind === "ok") this.rearmPollIfIdle(entry);
  }

  private kick(entry: Entry<TTopic>, fresh: boolean): void {
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    if (!entry.hasServer && entry.status !== "loading") {
      entry.status = "loading";
      this.bump(entry);
      if (this.disposed || this.suspended || entry.refcount <= 0) return;
    }
    if (fresh && entry.activeRead?.fresh) {
      entry.pendingInvalidation = true;
      return;
    }
    void this.readEntryOutcome(entry, { fresh, quiet: false })
      .catch(() => undefined)
      .finally(() => this.rearmPollIfIdle(entry));
  }

  private readEntryOutcome<T = unknown>(
    entry: Entry<TTopic>,
    options: { fresh: boolean; quiet: boolean },
  ): Promise<ReadOutcome<T>> {
    if (this.disposed) return Promise.resolve({ kind: "disposed" });
    if (this.suspended) return Promise.resolve({ kind: "suspended" });
    const startedRetained = entry.refcount > 0;
    const seq = (entry.readSeq += 1);
    const controller = new AbortController();
    entry.controllers.add(controller);
    for (const prior of entry.controllers) if (prior !== controller) prior.abort();
    const isCurrent = () =>
      !this.disposed &&
      !this.suspended &&
      entry.readSeq === seq &&
      (!startedRetained || entry.refcount > 0);
    const signal = options.fresh ? this.markFreshMarker(controller.signal) : controller.signal;

    const slot: ActiveRead = {
      seq,
      fresh: options.fresh,
      promise: null as unknown as Promise<ReadOutcome<unknown>>,
    };
    entry.activeRead = slot;

    const promise = (async (): Promise<ReadOutcome<T>> => {
      const reader = this.reader;
      if (!entry.load && !reader) throw new Error("ResourceStore: no reader configured");
      try {
        const data = (
          entry.load
            ? await entry.load(signal)
            : await reader!.read(entry.url, entry.normalize, {
                signal,
                headers: this.headers(),
                fail: (status: number, detail: string) => {
                  if (!isCurrent()) throw abortError();
                  return this.fail(status, detail);
                },
                isCurrent,
              })
        ) as T;
        if (this.disposed) return { kind: "disposed" };
        if (this.suspended) return { kind: "suspended" };
        if (!isCurrent()) return { kind: "superseded" };
        const etag = reader ? reader.etagOf(entry.url) : null;
        const dataChanged = !entry.hasServer || !Object.is(entry.server, data);
        const confirmedUnchanged = entry.hasServer && !dataChanged;
        const errorChanged = entry.error !== null;
        entry.server = data;
        entry.hasServer = true;
        entry.etag = etag;
        entry.updatedAt = this.now();
        entry.lastUsed = entry.updatedAt;
        entry.error = null;
        entry.status = "ready";
        if (!options.quiet && (dataChanged || errorChanged || confirmedUnchanged)) this.bump(entry);
        return { kind: "ok", data };
      } catch (error) {
        if (this.disposed) return { kind: "disposed" };
        if (this.suspended) return { kind: "suspended" };
        if (!isCurrent() || controller.signal.aborted || isAbortError(error))
          return { kind: "superseded" };
        const nextError = error instanceof Error ? error : new Error(String(error));
        const msgChanged = entry.error?.message !== nextError.message;
        entry.error = nextError;
        entry.status = entry.hasServer ? "ready" : "error";
        if (!options.quiet && msgChanged) this.bump(entry);
        throw nextError;
      } finally {
        entry.controllers.delete(controller);
        const wasActive = entry.activeRead?.seq === seq;
        if (wasActive) entry.activeRead = null;
        if (wasActive && entry.pendingInvalidation) {
          queueMicrotask(() => {
            if (this.disposed || this.suspended || entry.refcount <= 0) {
              entry.pendingInvalidation = false;
              return;
            }
            if (entry.pendingInvalidation && entry.activeRead === null) {
              entry.pendingInvalidation = false;
              this.invalidateEntry(entry);
            }
          });
        }
      }
    })();

    slot.promise = promise as Promise<ReadOutcome<unknown>>;
    return promise;
  }
}
