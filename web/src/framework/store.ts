// Standalone local-first reactive resource store (zero imports outside framework/).
// Provides ref-counted URL/loader registry, bounded LRU, visibility/SSE-aware polling,
// URL-scoped subscriptions, and sign-out suspension epochs.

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

const abortError = (): DOMException => new DOMException("The operation was aborted.", "AbortError");

export const DEFAULT_POLL_INTERVAL_MS = 2_000;
export const DEFAULT_HIDDEN_INTERVAL_MS = 60_000;
export const LIVE_STRETCH = 4;
export const CHECKED_AT_INTERVAL_MS = 30_000;
export const MAX_MISSING_SNAPSHOTS = 256;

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
  readonly status: ResourceStatus;
  readonly error: Error | null;
  readonly etag: string | null;
  readonly updatedAt: number | null;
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
  markRevalidate?: FreshSignalMarker;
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

type ReadOutcome<T> =
  | { kind: "ok"; data: T | null }
  | { kind: "disposed" }
  | { kind: "suspended" }
  | { kind: "superseded" };

type ReadUrgency = "shared" | "revalidate" | "fresh";

interface ActiveRead {
  readonly seq: number;
  readonly urgency: ReadUrgency;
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
  private readonly missingSnapshots = new Map<string, ResourceSnapshot<unknown>>();
  private readonly listeners = new Map<string, Set<() => void>>();
  private readonly legacyListeners = new Set<() => void>();
  private readonly resetListeners = new Set<() => void>();
  private readonly reader: ResourceReader | null;
  private readonly markFreshMarker: FreshSignalMarker;
  private readonly markRevalidateMarker: FreshSignalMarker;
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
  private disposed = false;
  private suspended = false;
  private _resetCount = 0;

  get resetCount(): number {
    return this._resetCount;
  }

  constructor(deps: ResourceStoreDeps<TSignal, TTopic> = {}) {
    this.reader = deps.reader ?? null;
    this.markFreshMarker = deps.markFresh ?? ((s) => s);
    this.markRevalidateMarker = deps.markRevalidate ?? ((s) => s);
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

  has(url: string): boolean {
    return this.entries.has(url);
  }

  register<T>(spec: ResourceSpec<T, TTopic>): ResourceHandle<T> {
    const key = resourceSpecKey(spec);
    this.missingSnapshots.delete(key);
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

  private canRun(entry: Entry<TTopic>): boolean {
    return !this.disposed && !this.suspended && entry.refcount > 0;
  }

  private removeTopicUrl(topic: TTopic, url: string): void {
    const urls = this.topicIndex.get(topic);
    urls?.delete(url);
    if (urls?.size === 0) this.topicIndex.delete(topic);
  }

  private stopEntry(entry: Entry<TTopic>, clearPending = false): void {
    this.clearPollTimer(entry);
    this.clearInvalidationTimer(entry);
    if (clearPending) entry.pendingInvalidation = false;
    for (const c of entry.controllers) c.abort();
    entry.controllers.clear();
  }

  private resyncPollCadence(entry: Entry<TTopic>, changed: boolean): void {
    if (changed && this.canRun(entry) && entry.pollTimer !== undefined) {
      this.clearPollTimer(entry);
      this.schedulePoll(entry);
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
      this.removeTopicUrl(t, entry.url);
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
    this.resyncPollCadence(entry, changed);
  }

  private handleFor<T>(entry: Entry<TTopic>): ResourceHandle<T> {
    return {
      url: entry.url,
      retain: () => this.retain(entry.url),
      refresh: (options) => this.refresh<T>(entry.url, options),
      snapshot: () => this.getSnapshot<T>(entry.url),
    };
  }

  subscribe(listener: () => void, url?: string): () => void {
    if (url === undefined) {
      this.legacyListeners.add(listener);
      return () => this.legacyListeners.delete(listener);
    }
    let listeners = this.listeners.get(url);
    if (!listeners) {
      listeners = new Set();
      this.listeners.set(url, listeners);
    }
    listeners.add(listener);
    return () => {
      listeners.delete(listener);
      if (listeners.size === 0) this.listeners.delete(url);
    };
  }

  subscribeReset(listener: () => void): () => void {
    this.resetListeners.add(listener);
    return () => this.resetListeners.delete(listener);
  }

  getSnapshot<T>(url: string): ResourceSnapshot<T> {
    const entry = this.entries.get(url);
    if (entry) return entry.snapshot as ResourceSnapshot<T>;
    const cached = this.missingSnapshots.get(url);
    if (cached) {
      this.missingSnapshots.delete(url);
      this.missingSnapshots.set(url, cached);
      return cached as ResourceSnapshot<T>;
    }
    if (this.missingSnapshots.size >= MAX_MISSING_SNAPSHOTS) {
      let victim: string | undefined;
      for (const key of this.missingSnapshots.keys()) {
        if (!this.listeners.has(key)) {
          victim = key;
          break;
        }
      }
      victim ??= this.missingSnapshots.keys().next().value;
      if (victim !== undefined) this.missingSnapshots.delete(victim);
    }
    const missing: ResourceSnapshot<unknown> = {
      url,
      data: null,
      status: "idle",
      error: null,
      etag: null,
      updatedAt: null,
      revision: 0,
    };
    this.missingSnapshots.set(url, missing);
    return missing as ResourceSnapshot<T>;
  }

  retain(url: string): () => void {
    const entry = this.requireEntry(url);
    const prevTotal = this.totalRefcount();
    entry.refcount += 1;
    entry.lastUsed = this.now();
    if (this.suspended && prevTotal === 0) this.suspended = false;
    if (entry.refcount === 1) this.kick(entry, "shared");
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
      this.stopEntry(entry);
      this.enforceCapacity();
    }
  }

  async refresh<T>(url: string, options: { fresh?: boolean } = {}): Promise<T> {
    const entry = this.requireEntry(url);
    if (this.suspended) return entry.snapshot.data as T;
    try {
      await this.readEntryOutcome<T>(entry, {
        urgency: options.fresh ? "fresh" : "shared",
        quiet: false,
      });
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
    this.kick(entry, "revalidate");
  }

  private invalidateEntry(entry: Entry<TTopic>): void {
    if (!this.canRun(entry) || !this.visible) return;
    if (entry.activeRead && entry.activeRead.urgency !== "shared") {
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
            if (this.canRun(entry) && this.visible) this.invalidateEntry(entry);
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
      if (visible) this.kick(entry, "revalidate");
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
      this.kick(entry, "revalidate");
    }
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
    this.resyncPollCadence(entry, true);
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    for (const entry of this.entries.values()) this.stopEntry(entry, true);
    const missingUrls = [...this.missingSnapshots.keys()];
    this.missingSnapshots.clear();
    for (const url of missingUrls) if (!this.entries.has(url)) this.notifyListeners(url);
    this.listeners.clear();
    this.legacyListeners.clear();
    this.resetListeners.clear();
  }

  resetData(options?: { revalidate?: boolean }): void {
    const revalidate = options?.revalidate ?? true;
    this._resetCount += 1;
    this.suspended = !revalidate;
    const missingUrls = [...this.missingSnapshots.keys()];
    this.missingSnapshots.clear();
    for (const entry of this.entries.values()) {
      const hadPaintSeed = entry.load !== null && !entry.hasServer && entry.server !== undefined;
      const changed =
        entry.hasServer ||
        entry.error !== null ||
        entry.status !== "idle" ||
        entry.etag !== null ||
        entry.updatedAt !== null ||
        hadPaintSeed;

      entry.readSeq += 1;
      this.stopEntry(entry, true);
      entry.activeRead = null;
      entry.lastInvalidationAt = null;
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
          if (this.canRun(entry)) this.kick(entry, "fresh");
        }, 0);
      }
    }
    for (const url of this.entries.keys()) this.notifyListeners(url);
    for (const url of missingUrls) if (!this.entries.has(url)) this.notifyListeners(url);
    for (const listener of [...this.resetListeners]) listener();
  }

  private notifyListeners(url: string): void {
    for (const listener of [...(this.listeners.get(url) ?? [])]) listener();
    for (const listener of [...this.legacyListeners]) listener();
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

  private buildSnapshot(entry: Entry<TTopic>): ResourceSnapshot<unknown> {
    return {
      url: entry.url,
      data: entry.server ?? null,
      status: entry.status,
      error: entry.error,
      etag: entry.etag,
      updatedAt: entry.updatedAt,
      revision: entry.revision,
    };
  }

  private bump(entry: Entry<TTopic>): void {
    entry.revision += 1;
    entry.snapshot = this.buildSnapshot(entry);
    this.notifyListeners(entry.url);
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
    if (!this.canRun(entry)) return;
    const delay = this.pollDelay(entry);
    if (delay === null) return;
    entry.pollTimer = this.setTimer(() => {
      entry.pollTimer = undefined;
      void this.pollTick(entry);
    }, delay);
  }

  private rearmPollIfIdle(entry: Entry<TTopic>): void {
    if (
      !this.canRun(entry) ||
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
    this.stopEntry(entry, true);
    entry.readSeq += 1;
    entry.activeRead = null;
    for (const t of [...this.topicIndex.keys()]) this.removeTopicUrl(t, entry.url);
    this.entries.delete(entry.url);
  }

  private async pollTick(entry: Entry<TTopic>): Promise<void> {
    if (!this.canRun(entry)) return;
    if (entry.activeRead !== null) {
      if (this.canRun(entry) && entry.pollTimer === undefined) this.schedulePoll(entry);
      return;
    }
    let outcome: ReadOutcome<unknown> | null = null;
    try {
      outcome = await this.readEntryOutcome(entry, { urgency: "shared", quiet: false });
    } catch {
      /* recorded on snapshot */
    }
    if (outcome === null || outcome.kind === "ok") this.rearmPollIfIdle(entry);
  }

  private kick(entry: Entry<TTopic>, urgency: ReadUrgency): void {
    if (!this.canRun(entry)) return;
    if (!entry.hasServer && entry.status !== "loading") {
      entry.status = "loading";
      this.bump(entry);
      if (!this.canRun(entry)) return;
    }
    if (urgency === "revalidate" && entry.activeRead && entry.activeRead.urgency !== "shared") {
      entry.pendingInvalidation = true;
      return;
    }
    if (urgency === "fresh" && entry.activeRead?.urgency === "fresh") {
      entry.pendingInvalidation = true;
      return;
    }
    void this.readEntryOutcome(entry, { urgency, quiet: false })
      .catch(() => undefined)
      .finally(() => this.rearmPollIfIdle(entry));
  }

  private readEntryOutcome<T = unknown>(
    entry: Entry<TTopic>,
    options: { urgency: ReadUrgency; quiet: boolean },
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
    const signal =
      options.urgency === "fresh"
        ? this.markFreshMarker(controller.signal)
        : options.urgency === "revalidate"
          ? this.markRevalidateMarker(controller.signal)
          : controller.signal;

    const slot: ActiveRead = {
      seq,
      urgency: options.urgency,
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
        const errorChanged = entry.error !== null;
        entry.server = data;
        entry.hasServer = true;
        entry.etag = etag;
        entry.updatedAt = this.now();
        entry.lastUsed = entry.updatedAt;
        entry.error = null;
        entry.status = "ready";
        if (!options.quiet && (dataChanged || errorChanged)) this.bump(entry);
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
