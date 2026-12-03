// Local-first reactive resource store for the web client framework (issue
// #389; decoupled from the app shell in Wave 6 Slice 1 / issue #484). This
// module has ZERO imports from outside `framework/`: the validated ETag/304
// reader, the fresh-signal marker and the SSE signal→topic resolver are
// injected as the small structural interfaces below (`ResourceReader`,
// `FreshSignalMarker`, `TopicResolver`), so the kernel stays standalone and
// the boundary ratchet (`web/test/frameworkBoundary.test.ts`) can forbid
// every upward (`../`) import.
//
// The production wiring is `web/src/appStore.ts`: it injects api.ts's
// shared `Validated` reader (`reads`), `markFresh` from `../validated.ts`
// and `topicsOf` from `../stream.ts`. Tests inject `new Validated(fetch)`
// and the same two functions.
//
// On top it adds: a URL registry with SSE topic tags and reference-counted
// subscriptions; an optional bounded LRU (`maxEntries`) that evicts only
// `refcount === 0`, non-pinned entries during register/release (pinned and
// retained entries are safe), and aborts an entry's in-flight controllers
// when its last claim releases; a visibility/SSE-aware polling scheduler
// (fast poll while visible and the stream is down, 4× backstop while the
// stream is healthy, slow poll while hidden, paused when hidden *and* SSE
// healthy; immediate fresh revalidation on visibility return or SSE
// reconnect); and an optimistic mutation overlay with deterministic server
// reconciliation (`commitMutation` revalidates fresh and lets server truth
// replace the overlay; `rollbackMutation` drops it).
//
// Timers, clock and the reader are injectable, and the module imports no
// React or DOM API at module scope, so every behavior is tested in pure
// Node. The React binding is in `react.ts`.

/** Options passed to an injected {@link ResourceReader} on every read. */
export interface ResourceReadOptions {
  readonly signal: AbortSignal;
  readonly headers: Record<string, string>;
  /** Build the error for a non-ok response. The store wraps the injected
   * builder with its epoch guard so a stale read never runs app side
   * effects (e.g. the 401 unauthorized sync). */
  readonly fail: (status: number, detail: string) => Error;
  /** True while this read still owns the entry's latest sequence and the
   * store is alive and not suspended. */
  readonly isCurrent?: () => boolean;
}

/** The structural reader contract the store needs: a normalized read with
 * ETag/If-None-Match 304 structural sharing and the last ETag for a URL.
 * `Validated` in `../validated.ts` satisfies this exactly. */
export interface ResourceReader {
  read<T>(
    url: string,
    normalize: (raw: unknown) => T,
    options: ResourceReadOptions,
  ): Promise<T>;
  etagOf(url: string): string | null;
}

/** Mark a read signal as a fresh (`no-cache`) validation. The production
 * implementation is `markFresh` in `../validated.ts`; the default is the
 * identity marker. */
export type FreshSignalMarker = (signal: AbortSignal) => AbortSignal;

/** Map an opaque live signal to the resource topics it invalidates. The
 * production implementation is `topicsOf` in `../stream.ts`; the default
 * resolves no topics. */
export type TopicResolver<TSignal, TTopic extends string = string> = (
  signal: TSignal,
) => readonly TTopic[];

/** Minimal fetch shape for harnesses that build a reader from a fetch. */
export type StoreFetch = (url: string, init: RequestInit) => Promise<Response>;

/** The standard AbortError the store rejects/throws with across epochs. */
function abortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

/** Poll cadence while visible and the SSE stream is not connected. */
export const DEFAULT_POLL_INTERVAL_MS = 2_000;
/** Backstop stretch while visible and SSE is healthy (the unified
 * `useStorePoll` cadence helper applies the same 4× stretch). */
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

/** Cadence and lifecycle knobs shared by both registration shapes. */
export interface ResourceCadence<TTopic extends string = string> {
  /** SSE topics whose signals invalidate this resource. */
  topics?: readonly TTopic[];
  /** Pinned entries are never evicted by the bounded LRU (the singleton
   * Home read is pinned even while its consumer releases between views). */
  pinned?: boolean;
  /** Poll interval while visible and SSE is down (default 2000 ms). */
  intervalMs?: number;
  /** Backstop interval while visible and SSE is healthy (default 4×). */
  liveIntervalMs?: number;
  /** Slow interval while hidden and SSE is down (default 60000 ms). */
  hiddenIntervalMs?: number;
}

/** A URL-backed resource: the kernel's injected ETag/304 reader fetches
 * `url` and runs `normalize` on every answer. `initial` is a ready seed
 * value (e.g. a sessionStorage peek) that counts as server truth. */
export interface ResourceUrlSpec<T, TTopic extends string = string>
  extends ResourceCadence<TTopic> {
  url: string;
  /** Normalize a raw server answer into the resource model. */
  normalize: (raw: unknown) => T;
  load?: undefined;
  /** Seed value (e.g. from a snapshot cache); a refresh replaces it. */
  initial?: T;
}

/** A custom-loader resource (Wave 6 Slice 2 `useStorePoll`): the caller
 * owns the fetch (typically an api.ts `fetchX(signal)`), but the read still
 * traverses the kernel's identical sequence/abort/fold/dedupe/LRU/
 * fail-suppression lifecycle. The registry key is an arbitrary stable
 * string (often the poll's dynamic key). `initial` is a synchronous
 * hydration thunk used ONLY at first registration while idle and the store
 * is not suspended; its result paints immediately but is NOT reconciled
 * server truth (the first real fold replaces it). */
export interface ResourceLoadSpec<T, TTopic extends string = string>
  extends ResourceCadence<TTopic> {
  key: string;
  /** Perform the read. The signal is already fresh-marked for fresh reads
   * (`refresh({fresh:true})`, SSE/visibility kicks and commit reads). */
  load: (signal: AbortSignal) => Promise<T>;
  url?: undefined;
  normalize?: undefined;
  /** Hydration thunk for instant first paint; cleared by `resetData`. */
  initial?: () => T | null;
}

/** Strict discriminated registration union: either a URL + normalizer pair
 * or a custom key + loader pair. The two forms never mix; `load` being a
 * function is the runtime/TS branch. */
export type ResourceSpec<T, TTopic extends string = string> =
  | ResourceUrlSpec<T, TTopic>
  | ResourceLoadSpec<T, TTopic>;

/** The registry map key of a spec (URL form uses its URL; load form its
 * arbitrary key). */
export function resourceSpecKey<T, TTopic extends string>(
  spec: ResourceSpec<T, TTopic>,
): string {
  return typeof spec.load === "function" ? spec.key : spec.url;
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

export interface ResourceStoreDeps<
  TSignal = unknown,
  TTopic extends string = string,
> {
  /** Inject the ETag/304 reader (production: api.ts's shared `reads`, or
   * `new Validated(fetch)` in tests). Required for any read path; a store
   * built without one only serves idle snapshots. */
  reader?: ResourceReader;
  /** Mark a fresh read's signal with the no-cache marker (default identity). */
  markFresh?: FreshSignalMarker;
  /** Resolve an SSE signal to the topics it invalidates (default: none). */
  resolveTopics?: TopicResolver<TSignal, TTopic>;
  /** Maximum registered entries. When the registry exceeds this, the
   * oldest entry with `refcount === 0` and `pinned === false` is evicted
   * during register/release. Pinned and retained entries are never victims;
   * if every entry is protected the cap is exceeded rather than unsafe
   * eviction. Default unbounded. */
  maxEntries?: number;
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
  /** Minimum gap in injected-clock milliseconds between two
   *  invalidation-driven reads for the same entry. The app singleton uses
   *  750 ms to enforce the legacy SSE invalidation throttle. 0 (default)
   *  disables the gap: every idle invalidation fires immediately while
   *  burst coalescing still applies whenever a fresh read is in flight. */
  minInvalidationGapMs?: number;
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

/** Arbitration result of one read. `ok` carries the normalized answer that
 * was folded into the entry; `superseded` means a newer read for the same
 * entry won the per-entry epoch (this read's controller was aborted);
 * `disposed` means the store was disposed while the read was in flight;
 * `suspended` means a real sign-out epoch put the store in its suspended ADT
 * state — no read starts while suspended, and an in-flight read settling
 * after the wipe is reported as `suspended` instead of being folded or
 * hand-off-looped. Genuine HTTP/network failures are NOT outcomes: they
 * reject the read promise after the error is recorded on the entry. */
type ReadOutcome<T> =
  | { kind: "ok"; data: T | null }
  | { kind: "disposed" }
  | { kind: "suspended" }
  | { kind: "superseded" };

/** The single most recent in-flight (or just-settled) read of an entry, used
 * so a commit whose own read was superseded can join the fresh replacement
 * read instead of starting a competing one. Cleared from `finally` only when
 * the entry still points at this exact sequence. */
interface ActiveRead {
  readonly seq: number;
  /** Whether the read asked for a fresh (`no-cache`) answer. */
  readonly fresh: boolean;
  /** The read's outcome promise. Mutable: the slot is published BEFORE the
   *  async IIFE starts (R3 R2-6) and the promise is attached immediately
   *  after the IIFE is created, so a synchronous loader throw still runs
   *  the finally with the slot already owned by this seq. */
  promise: Promise<ReadOutcome<unknown>>;
}

interface Entry<TTopic extends string = string> {
  /** The registry key: the URL for URL specs, the arbitrary key for
   * custom-loader specs. */
  readonly url: string;
  /** Normalizer for URL-form reads; a passthrough for load-form entries.
   * Refreshed on re-register so live spec updates take effect. */
  normalize: (raw: unknown) => unknown;
  /** Custom loader for load-form specs; null for URL-backed entries (which
   * go through the injected `ResourceReader`). Refreshed on re-register so
   * a stable hook delegate always calls the latest loader closure. */
  load: ((signal: AbortSignal) => Promise<unknown>) | null;
  /** Mutable tag set: live re-registration reconciles topic membership. */
  topics: Set<TTopic>;
  // Cadence is registration default but may be refined at runtime by
  // configureCadence (a view switching fast/slow).
  intervalMs: number;
  liveIntervalMs: number;
  hiddenIntervalMs: number;
  refcount: number;
  /** Monotonic claim epoch (PR #506 R3 R2-2): incremented whenever the last
   *  retain release drops `refcount` to 0. A commit captures the epoch at
   *  start; if the claim is released and immediately re-acquired inside the
   *  settlement window (refcount restored to 1), the mismatch still marks
   *  the commit's consumer claim as replaced and the commit aborts. */
  claimEpoch: number;
  /** Monotonic-injected clock timestamp of the last register/retain/read;
   * the LRU tie-break (Map insertion order breaks equal timestamps). */
  lastUsed: number;
  /** Pinned entries (the singleton Home read) are never LRU-evicted. */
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
  /** Monotonic sequence of reads started for this entry; a read captures
   * its value and is stale once a newer read starts or the store disposes. */
  readSeq: number;
  /** Every currently in-flight read's controller (including reads that were
   * superseded but have not settled yet); dispose aborts all of them. */
  controllers: Set<AbortController>;
  /** The latest read started for this entry (its outcome promise), or null
   * once it settled and no newer read replaced it. Periodic polls skip while
   * this is non-null so a max-age tick never cancels an in-flight fresh
   * commit or SSE invalidation read. */
  activeRead: ActiveRead | null;
  /** A fresh invalidation arrived while a fresh read was already in flight.
   * The burst is coalesced onto this single flag; the in-flight read's
   * finally starts exactly one trailing fresh read via a microtask. */
  pendingInvalidation: boolean;
  /** Injected-clock timestamp of the last invalidation-driven read that
   * actually fired for this entry (null until the first). The optional
   * `minInvalidationGapMs` throttle compares against it. */
  lastInvalidationAt: number | null;
  /** The single deferred gap-throttle timer for this entry (`undefined`
   * when none is armed). Cleared on release-to-zero, eviction, reset,
   * dispose and tab hide. */
  invalidationTimer: unknown;
}

function defaultFail(status: number, detail: string): Error {
  return new Error(`HTTP ${status}${detail ? `: ${detail}` : ""}`);
}

function isAbortError(error: unknown): boolean {
  return (
    error instanceof DOMException && error.name === "AbortError"
  ) || (error instanceof Error && error.name === "AbortError");
}

/** The registry/store itself. One instance per app (or per test harness).
 * `TSignal` is the host's live-signal type and `TTopic` its topic union;
 * the decoupled kernel defaults both to `unknown`/`string`. */
export class ResourceStore<TSignal = unknown, TTopic extends string = string> {
  private readonly entries = new Map<string, Entry<TTopic>>();
  private readonly topicIndex = new Map<TTopic, Set<string>>();
  private readonly mutationsById = new Map<string, { entry: Entry<TTopic>; mutation: MutationRecord }>();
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
  /** R5 ADT closure: the store is suspended across a real sign-out
   *  (`resetData({ revalidate: false })`). While suspended EVERY scheduling
   *  and fetch entry point is a no-op — cancelled `kick()`/`pollTick()`
   *  settlements cannot re-arm the poll loop, and a `visibilitychange` back
   *  to visible (or an SSE reconnect) records the new state but starts no
   *  read. Suspension clears only when a brand-new session mounts
   *  (`retain` with the total refcount at 0), via `resume()`, or via a
   *  revalidating epoch (`resetData({ revalidate: true })`). */
  private suspended = false;
  /** PR #506 R3 R2-1: monotonic reset epoch. Advanced by EVERY resetData()
   *  call — including wipes whose entries all held null/unchanged data and
   *  therefore fired no per-entry `bump`. React components read it through
   *  `useStoreResetCount` to epoch-gate component-local caches (the last
   *  card kept across loads, the seen-mission ids, the picked mission) so a
   *  reset drops them immediately instead of repainting the prior epoch. */
  private _resetCount = 0;

  /** Current reset epoch; changes once per `resetData()` and is observed by
   *  the `useStoreResetCount` external-store hook. */
  get resetCount(): number {
    return this._resetCount;
  }

  constructor(deps: ResourceStoreDeps<TSignal, TTopic> = {}) {
    this.reader = deps.reader ?? null;
    this.markFreshMarker = deps.markFresh ?? ((signal) => signal);
    this.resolveTopicsFn = deps.resolveTopics ?? (() => []);
    this.maxEntries =
      deps.maxEntries && deps.maxEntries > 0 ? Math.floor(deps.maxEntries) : null;
    this.now = deps.now ?? (() => Date.now());
    this.setTimer = deps.setTimer ?? ((callback, delayMs) => setTimeout(callback, delayMs));
    this.clearTimer = deps.clearTimer ?? ((handle) => clearTimeout(handle as ReturnType<typeof setTimeout>));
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

  /** The injected ETag reader (tests assert on its kept map via
   * `etagOf`). Throws if the store was constructed without a reader. */
  get validated(): ResourceReader {
    if (!this.reader) throw new Error("ResourceStore: no reader configured");
    return this.reader;
  }

  /** Whether a URL currently has a registered entry (false after LRU
   * eviction or before registration). */
  has(url: string): boolean {
    return this.entries.has(url);
  }

  /** Register a resource. Registration is keyed by the spec's URL (URL
   * form) or arbitrary key (custom-loader form). A first registration
   * creates the entry and applies any synchronous hydration seed. A repeat
   * registration with the SAME key is a live update (Wave 6 Slice 2): the
   * loader/normalizer, topic tags and cadence are refreshed from the new
   * spec WITHOUT resetting data, bumping the snapshot or kicking a read; a
   * cadence change while the entry is retained and its timer armed re-arms
   * the poll promptly. This lets a render-phase hook re-register every
   * render with inline option objects without restarting reads. */
  register<T>(spec: ResourceSpec<T, TTopic>): ResourceHandle<T> {
    const key = resourceSpecKey(spec);
    const existing = this.entries.get(key);
    if (existing) {
      // P1-1 (R2): a key must never switch source kind. The hook namespaces
      // its custom-loader keys (`poll:<raw>`) and App namespaces session
      // keys (`session:<id>`) precisely so hook keys cannot collide with
      // URL-backed registrations; this explicit throw is the kernel-level
      // tooth for any future direct caller that does collide.
      const existingIsLoad = existing.load !== null;
      const nextIsLoad = typeof spec.load === "function";
      if (existingIsLoad !== nextIsLoad) {
        throw new Error(
          `ResourceStore: key ${key} is already registered with a ${
            existingIsLoad ? "custom-load" : "url"
          } source; switching it to a ${nextIsLoad ? "custom-load" : "url"} source is not allowed`,
        );
      }
      this.applySpecUpdate(existing, spec);
      return this.handleFor<T>(existing);
    }

    const isLoad = typeof spec.load === "function";
    const intervalMs = spec.intervalMs ?? this.defaultIntervalMs;
    // Custom-loader hydration is a thunk evaluated only at first
    // registration, only while idle and only when the store is not
    // suspended. A non-null seed paints immediately but stays a paint
    // seed (hasServer=false): the first real fold becomes server truth.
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
        ? ((raw: unknown) => raw)
        : ((spec as ResourceUrlSpec<T, TTopic>).normalize as (raw: unknown) => unknown),
      load: isLoad
        ? (spec.load as (signal: AbortSignal) => Promise<unknown>)
        : null,
      topics: new Set<TTopic>(spec.topics ?? []),
      intervalMs,
      liveIntervalMs: spec.liveIntervalMs ?? intervalMs * 4,
      hiddenIntervalMs: spec.hiddenIntervalMs ?? DEFAULT_HIDDEN_INTERVAL_MS,
      refcount: 0,
      claimEpoch: 0,
      lastUsed: this.now(),
      pinned: spec.pinned ?? false,
      // URL-form `initial` is reconciled server truth (existing semantics);
      // a load-form thunk seed is only an optimistic first paint.
      server: isLoad ? undefined : seed,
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
      controllers: new Set<AbortController>(),
      activeRead: null,
      pendingInvalidation: false,
      lastInvalidationAt: null,
      invalidationTimer: undefined,
    };
    if (isLoad && hasSeed) {
      // Paint seed lives in `server` for effectiveData but hasServer stays
      // false so the first fold is treated as the first server answer.
      entry.server = seed;
    }
    entry.snapshot = this.buildSnapshot(entry);
    this.entries.set(key, entry);
    this.indexTopics(entry.url, entry.topics);
    // A1 (Wave 6 Slice 2): the entry being registered is protected from
    // THIS capacity sweep — registration inserts at size cap+1 and the
    // hook's immediate retain has not run yet, so without protection the
    // brand-new refcount-0 entry would be the sole eligible victim and
    // evict itself before its consumer claims it. Other entries are still
    // reclaimed normally; the cap is exceeded only when every older entry
    // is protected too.
    this.enforceCapacity(key);
    return this.handleFor<T>(entry);
  }

  /** Add a URL's topic tags to the reverse index. */
  private indexTopics(url: string, topics: ReadonlySet<TTopic>): void {
    for (const topic of topics) {
      let urls = this.topicIndex.get(topic);
      if (!urls) {
        urls = new Set<string>();
        this.topicIndex.set(topic, urls);
      }
      urls.add(url);
    }
  }

  /** Refresh a live re-registration's mutable spec fields. Topic index
   * membership is reconciled (removed tags drop the URL); cadence changes
   * re-arm an armed timer promptly. No snapshot bump and no read kick. */
  private applySpecUpdate<T>(
    entry: Entry<TTopic>,
    spec: ResourceSpec<T, TTopic>,
  ): void {
    const isLoad = typeof spec.load === "function";
    entry.load = isLoad
      ? (spec.load as (signal: AbortSignal) => Promise<unknown>)
      : null;
    if (!isLoad) {
      entry.normalize = (spec as ResourceUrlSpec<T, TTopic>).normalize as (
        raw: unknown,
      ) => unknown;
    }
    // Reconcile topic tags against the reverse index.
    const nextTopics = new Set<TTopic>(spec.topics ?? []);
    for (const topic of [...entry.topics]) {
      if (nextTopics.has(topic)) continue;
      const urls = this.topicIndex.get(topic);
      urls?.delete(entry.url);
      if (urls && urls.size === 0) this.topicIndex.delete(topic);
      entry.topics.delete(topic);
    }
    const added: TTopic[] = [];
    for (const topic of nextTopics) {
      if (!entry.topics.has(topic)) {
        entry.topics.add(topic);
        added.push(topic);
      }
    }
    if (added.length > 0) this.indexTopics(entry.url, new Set(added));
    const nextInterval = spec.intervalMs ?? this.defaultIntervalMs;
    const nextLive = spec.liveIntervalMs ?? nextInterval * 4;
    const nextHidden = spec.hiddenIntervalMs ?? DEFAULT_HIDDEN_INTERVAL_MS;
    const cadenceChanged =
      entry.intervalMs !== nextInterval ||
      entry.liveIntervalMs !== nextLive ||
      entry.hiddenIntervalMs !== nextHidden;
    entry.intervalMs = nextInterval;
    entry.liveIntervalMs = nextLive;
    entry.hiddenIntervalMs = nextHidden;
    if (
      cadenceChanged &&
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

  /** URLs tagged with a topic (for diagnostics and custom wiring). */
  urlsForTopic(topic: TTopic): readonly string[] {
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
    // Capture the whole-registry claim total BEFORE this claim: the R5 ADT
    // suspension is exited only by a genuinely new session mounting (every
    // signed-out view has already released). A late child retain while the
    // old signed-out shell is still tearing down sees prevTotal > 0 and
    // keeps the store suspended, so its first-claim kick is gated to zero
    // fetches.
    const prevTotal = this.totalRefcount();
    entry.refcount += 1;
    entry.lastUsed = this.now();
    if (this.suspended && prevTotal === 0) {
      this.suspended = false;
    }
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

  /** Release one claim. At zero claims the polling timer stops, every
   * in-flight read for the entry is aborted (its result has no consumer),
   * and the bounded LRU may reclaim this or another refcount-zero
   * non-pinned entry. Held data and ETags remain until eviction or reset. */
  release(url: string): void {
    const entry = this.entries.get(url);
    if (!entry) return;
    entry.refcount = Math.max(0, entry.refcount - 1);
    if (entry.refcount === 0) {
      // R3 R2-2: the consumer claim epoch advances on every final release.
      // An in-flight commit that captured the previous epoch is terminal even
      // if a synchronous re-retain restores refcount to 1 before its guard.
      entry.claimEpoch += 1;
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      for (const controller of entry.controllers) controller.abort();
      entry.controllers.clear();
      this.enforceCapacity();
    }
  }

  /** Force a read of a registered resource. `fresh` marks the signal so the
   * request sends `Cache-Control: no-cache` (and still sends the ETag).
   * The public return type stays the normalized snapshot data; the internal
   * [`ReadOutcome`] arbitration is consumed here and never leaks.
   *
   * Issue #484 item 6: a direct refresh can supersede a routine poll whose
   * tick already cleared its timer and started a read. When this
   * superseding read settles, the idle poll loop is re-armed idempotently
   * (the helper no-ops while a newer read owns the slot or the store is
   * suspended/disposed). */
  async refresh<T>(url: string, options: { fresh?: boolean } = {}): Promise<T> {
    const entry = this.requireEntry(url);
    // R5 ADT: while suspended (post-sign-out) a direct refresh must not
    // issue a network read; return the wiped snapshot's data (null) so a
    // stale caller cannot repopulate the store through this entry point.
    if (this.suspended) return entry.snapshot.data as T;
    try {
      await this.readEntryOutcome<T>(entry, { fresh: options.fresh ?? false, quiet: false });
    } finally {
      this.rearmPollIfIdle(entry);
    }
    return entry.snapshot.data as T;
  }

  /** Revalidate every active resource tagged with any of `topics`. */
  invalidateTopics(topics: readonly TTopic[] | TTopic): void {
    const wanted = new Set<TTopic>(Array.isArray(topics) ? topics : [topics]);
    const urls = new Set<string>();
    for (const topic of wanted) {
      for (const url of this.topicIndex.get(topic) ?? []) urls.add(url);
    }
    for (const url of urls) {
      const entry = this.entries.get(url);
      if (entry) this.invalidateEntry(entry);
    }
  }

  /** Cancel a pending gap-throttle invalidation timer for one entry. */
  private clearInvalidationTimer(entry: Entry<TTopic>): void {
    if (entry.invalidationTimer !== undefined) {
      this.clearTimer(entry.invalidationTimer);
      entry.invalidationTimer = undefined;
    }
  }

  /** Fire one invalidation-driven fresh read and stamp the gap clock.
   *  R3 R2-4: an immediate fire first cancels any armed trailing gap timer
   *  for this entry, so a stale overdue callback captured before the fire
   *  cannot later issue a duplicate read. */
  private fireInvalidation(entry: Entry<TTopic>): void {
    this.clearInvalidationTimer(entry);
    entry.lastInvalidationAt = this.now();
    this.kick(entry, true);
  }

  /**
   * Route one topic-invalidation frame through the lifecycle gates and the
   * optional per-entry minimum-gap throttle (Wave 6 Slice 2 R2 P1-4,
   * mirroring the legacy hook's 750 ms SSE throttle and hidden-tab silence):
   *
   *  - disposed / suspended / unretained / HIDDEN entries issue no read and
   *    arm no timer (a hidden tab stays silent; `setVisibility(true)` is
   *    the single fresh-read recovery);
   *  - a fresh read already in flight coalesces onto `pendingInvalidation`
   *    exactly as `kick` does — its finally emits the trailing read, which
   *    re-enters this throttle;
   *  - idle and inside the gap since the last invalidation read: arm ONE
   *    deferred timer for the remaining gap (further frames while it is
   *    armed are no-ops);
   *  - idle and past the gap (or gap disabled / no prior invalidation):
   *    fire immediately.
   *
   * Five frames at one clock instant therefore produce exactly one
   * immediate read plus one coalesced trailing read at the gap boundary —
   * never five reads.
   */
  private invalidateEntry(entry: Entry<TTopic>): void {
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    if (!this.visible) return;
    if (entry.activeRead !== null && entry.activeRead.fresh) {
      entry.pendingInvalidation = true;
      return;
    }
    const gap = this.minInvalidationGapMs;
    const lastAt = entry.lastInvalidationAt;
    if (gap > 0 && lastAt !== null) {
      const elapsed = this.now() - lastAt;
      if (elapsed < gap) {
        if (entry.invalidationTimer === undefined) {
          const remaining = gap - elapsed;
          entry.invalidationTimer = this.setTimer(() => {
            entry.invalidationTimer = undefined;
            if (
              !this.disposed &&
              !this.suspended &&
              this.visible &&
              entry.refcount > 0
            ) {
              // R3 R2-4: route the overdue callback back through the full
              // throttle/gate path instead of firing directly. If an
              // immediate frame already fired at the gap boundary (and
              // cleared this timer), the re-check sees the fresh
              // lastInvalidationAt, finds the elapsed time inside the gap
              // and re-arms a trailing timer rather than duplicating read.
              this.invalidateEntry(entry);
            }
          }, remaining);
        }
        return;
      }
    }
    this.fireInvalidation(entry);
  }

  /** Feed an SSE `TSignal` straight in: its topics are computed by the
   * injected resolver (`topicsOf` in the app wiring) and the tagged
   * resources revalidate fresh. */
  invalidateSignal(signal: TSignal): void {
    this.invalidateTopics(this.resolveTopicsFn(signal));
  }

  /** Document visibility changed. Returning visible triggers an immediate
   * fresh revalidation of every active resource and the fast cadence; hiding
   * reschedules the slow/paused cadence.
   *
   * R5 ADT: the visibility value is ALWAYS recorded (the real tab state
   * must survive while the signed-out TokenGate is shown), but while
   * `suspended` the transition returns before touching any entry — the Codex
   * R4 residual where a hidden tab's `visibilitychange` back to visible
   * after cross-tab sign-out fired a cookie-authenticated Home kick that
   * repopulated the wiped snapshot before React released the consumer. */
  setVisibility(visible: boolean): void {
    if (this.disposed) return;
    const changed = this.visible !== visible;
    this.visible = visible;
    if (this.suspended) return;
    if (!changed) return;
    for (const entry of this.activeEntries()) {
      this.clearPollTimer(entry);
      // A pending gap-deferred invalidation must not fire while hidden; the
      // visible transition below issues its own immediate fresh read.
      this.clearInvalidationTimer(entry);
      if (visible) this.kick(entry, true);
      else this.schedulePoll(entry);
    }
  }

  /** SSE connection state changed. A reconnect (`connected === true`) and a
   * transient failover (`connecting`/`retrying`, reported disconnected with
   * the default `kick: true`) recover with an immediate fresh revalidation (a
   * reconnect may have missed events; a disconnect means polling must take
   * over); the cadence then follows.
   *
   * R3 P1-1: a terminal stop-like state (`paused`/`unauthorized`/`idle` —
   * sign-out calls `live.stop()`, which emits `idle`) passes
   * `{ kick: false }`. The flag still updates the poll cadence, but the
   * transition returns without kicking reads and WITHOUT clearing a pending
   * `resetData()` 0ms trailing timer. The old unconditional kick cleared that
   * timer and started a fresh Home read inside the auth-epoch handler, racing
   * React's release and letting a cookie-authenticated answer repopulate the
   * wiped snapshot. The next natural poll or retain picks up the new cadence. */
  setSseConnected(connected: boolean, options?: { kick?: boolean }): void {
    if (this.disposed) return;
    const changed = this.sseConnected !== connected;
    // Always record the connection state (the cadence decision reads it
    // after recovery), even while suspended.
    this.sseConnected = connected;
    // R5 ADT: a status transition arriving during the signed-out suspension
    // (the sign-out `live.stop()` idle frame races the epoch wipe) must not
    // drive the entry loop. The explicit `kick: false` terminal mapping keeps
    // its R3 semantics: update cadence state but never kick or clear timers.
    if (this.suspended || options?.kick === false) return;
    // Same-value transitions are no-ops (the bridge can re-deliver status).
    if (!changed) return;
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

  /** True while the store is closed to all scheduling/fetch entry points
   *  after a signed-out wipe (see `suspended`). */
  get isSuspended(): boolean {
    return this.suspended;
  }

  /** Adjust one registered resource's polling cadence at runtime (e.g. a
   * view switches between a fast active tab and a slow settled view).
   * Omitted fields keep their current values. When the resource is held by
   * at least one consumer and a poll timer is armed, the timer is re-armed
   * immediately so the new delay takes effect from now rather than after the
   * old interval elapses. An unregistered URL is a no-op (registration is
   * owned by the resource hook). */
  configureCadence(
    url: string,
    cadence: {
      intervalMs?: number;
      liveIntervalMs?: number;
      hiddenIntervalMs?: number;
    },
  ): void {
    const entry = this.entries.get(url);
    if (!entry || this.disposed) return;
    if (cadence.intervalMs !== undefined) entry.intervalMs = cadence.intervalMs;
    if (cadence.liveIntervalMs !== undefined) entry.liveIntervalMs = cadence.liveIntervalMs;
    if (cadence.hiddenIntervalMs !== undefined) entry.hiddenIntervalMs = cadence.hiddenIntervalMs;
    // R5 ADT: never re-arm a poll while suspended; the recorded cadence
    // values take effect on the next resume/retain recovery.
    if (
      !this.suspended &&
      entry.refcount > 0 &&
      entry.pollTimer !== undefined
    ) {
      this.clearPollTimer(entry);
      this.schedulePoll(entry);
    }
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
   * start. Its read may be superseded by a newer fresh read — typically the
   * SSE invalidation that raced the commit. Instead of treating the
   * cancelled read's cached return as reconciliation (which used to remove
   * the overlay while the replacement was still pending, letting a later
   * 503 revert the UI and making a same-id retry fail with `unknown
   * optimistic mutation`), the commit follows the replacement read:
   *
   * - a `superseded` outcome joins the entry's current fresh `activeRead`
   *   promise when one exists (its HTTP errors propagate with the overlay
   *   intact), or starts another fresh read otherwise;
   * - a `disposed` outcome (or disposal mid-flight) rejects with
   *   `AbortError` without touching the overlay or publishing;
   * - only an `ok` outcome with the store alive removes the captured token
   *   (if it is still the pending record) and publishes exactly once.
   *
   * If the captured record was rolled back mid-flight and the caller retried
   * with the same external `id`, the retry is a new record with a new token
   * and the stale commit must not delete its overlay or its
   * `mutationsById` entry. The quiet read still folded new server truth, so
   * one snapshot is published to recompose any surviving overlays over it. */
  async commitMutation(id: string): Promise<void> {
    const record = this.mutationsById.get(id);
    if (!record) {
      // Issue #484 item 6: a sign-out wipe (or dispose) drops every
      // mutation index and puts the store in its suspended ADT state. A
      // commit for the missing / just-wiped id is then an aborted operation
      // and must reject with AbortError (the callers' sign-out cleanup
      // treats AbortError as expected), not a plain "unknown mutation".
      if (this.disposed || this.suspended) throw abortError();
      throw new Error(`ResourceStore: unknown optimistic mutation ${id}`);
    }
    const { entry, mutation: committed } = record;

    // R3 R2-2: capture the consumer-claim epoch at commit start. The
    // settlement window can contain a final release (refcount -> 0, which
    // increments claimEpoch) followed by an immediate re-retain (refcount
    // restored to 1); a refcount-only guard would then let the commit remove
    // the overlay and publish. The epoch/identity clauses catch the replaced
    // claim on EVERY settlement path before any bump/rethrow.
    const startClaimEpoch = entry.claimEpoch;
    const releasedOrReplaced = (): boolean =>
      this.disposed ||
      this.suspended ||
      entry.refcount === 0 ||
      entry.claimEpoch !== startClaimEpoch ||
      this.entries.get(entry.url) !== entry;

    // R6 P1/P2 closure: a commit starting while the store is suspended (a
    // sign-out epoch) fails fast with AbortError and never issues a read.
    if (this.disposed || this.suspended) {
      throw abortError();
    }
    // A2 (Wave 6 Slice 2): a commit with no live consumer is terminal too.
    // The optimistic record may survive a release (it is not wiped), but
    // reconciliation must not launch reads for a resource nobody holds; the
    // caller's continuation treats AbortError as the cancelled operation.
    if (entry.refcount <= 0) {
      throw abortError();
    }

    // Issue #484 item 6: whichever exit the reconciliation takes, a commit
    // read that superseded a routine poll must leave the poll loop armed
    // when the superseding read settles. The helper is idempotent and
    // no-ops when a newer read owns the slot or the entry is inactive.
    try {
      let outcome: ReadOutcome<unknown>;
      try {
        outcome = await this.readEntryOutcome(entry, { fresh: true, quiet: true });
      } catch (error) {
        // R3 R2-2: a final release / claim replacement landing in the window
        // between the quiet read's rejection and this catch is terminal:
        // reject AbortError and do NOT bump — the quiet-read error was
        // recorded on the entry but suppressed, and publishing it would
        // notify subscribers of a reconciliation whose consumer is gone.
        if (releasedOrReplaced()) throw abortError();
        // The quiet read recorded the failure on the entry but suppressed its
        // own notification; publish the error once so the snapshot reflects
        // the failed reconciliation. The overlay is never removed here.
        if (!this.disposed) this.bump(entry);
        throw error;
      }

      // Defensive bound on the superseded-read hand-off chain; each step moves
      // to a strictly newer read epoch, so the chain is finite in practice.
      let steps = 0;
      const maxSteps = 16;
      for (;;) {
        steps += 1;
        if (steps > maxSteps) {
          throw new Error("ResourceStore: commit reconciliation was superseded too many times");
        }

        if (outcome.kind === "ok") {
          // Issue #484 item 6 + R2 P1-3: suspension can engage in the same
          // settlement window (a quiet read folding ok exactly as the sign-out
          // wipe runs), and a final release / LRU eviction can drop the
          // consumer or identity in the same window. The terminal state
          // wins: reject AbortError and never remove the overlay or publish
          // the reconciled composition. The refcount/identity clauses are
          // defense-in-depth behind readEntryOutcome's own currentness guard.
          if (releasedOrReplaced()) {
            throw abortError();
          }
          const stillPending = entry.mutations.some(
            (candidate) => candidate.token === committed.token,
          );
          if (stillPending) {
            // Remove ONLY the record this commit captured. A same-external-id
            // retry created after a rollback carries a different token and is
            // left untouched.
            entry.mutations = entry.mutations.filter(
              (candidate) => candidate.token !== committed.token,
            );
            if (this.mutationsById.get(id)?.mutation.token === committed.token) {
              this.mutationsById.delete(id);
            }
          }
          // Publish the reconciled composition once: the captured overlay
          // removal, or — when the record was already rolled back and retried
          // with the same id — the surviving retry overlay recomposed over the
          // fresh server truth folded by the quiet read.
          this.bump(entry);
          return;
        }

        if (
          outcome.kind === "disposed" ||
          outcome.kind === "suspended" ||
          releasedOrReplaced()
        ) {
          // Disposal, a sign-out suspension, or a final release / claim
          // replacement (A2 + R3 R2-2) wins: keep the optimistic record and
          // publish nothing. A `suspended` outcome (or the suspended ADT
          // flag itself) must throw immediately — never loop the hand-off
          // chain or start a competing read while the store is suspended.
          // At refcount 0 the commit is terminal too: it must not join-and-loop
          // into a replacement read (the release aborted every controller).
          throw abortError();
        }

        // outcome.kind === "superseded": the commit's read lost the epoch to a
        // newer read. If the captured record is already gone, the caller rolled
        // it back (and may own a same-id retry); the newer read reconciles the
        // entry, so this stale commit exits without touching anything.
        const capturedStillPending = entry.mutations.some(
          (candidate) => candidate.token === committed.token,
        );
        if (!capturedStillPending) return;

        const active = entry.activeRead;
        if (active?.fresh) {
          // Join the in-flight fresh replacement (e.g. the SSE invalidation
          // that superseded us) instead of starting a competing read that would
          // supersede it in turn. Any HTTP error/503 from this promise rejects
          // the commit; removal happens only on a later `ok`.
          try {
            outcome = await active.promise;
          } catch (error) {
            // R4 R3-2: the joined replacement read can reject with its raw
            // error while the last consumer releases in the reaction gap
            // before this continuation runs. The claim-epoch guard must win
            // exactly as on the first settlement catch: reject AbortError and
            // leave the optimistic overlay record intact.
            if (releasedOrReplaced()) throw abortError();
            throw error;
          }
          continue;
        }

        try {
          outcome = await this.readEntryOutcome(entry, { fresh: true, quiet: true });
        } catch (error) {
          // R3 R2-2: same terminal-claim guard as the first settlement catch.
          if (releasedOrReplaced()) throw abortError();
          if (!this.disposed) this.bump(entry);
          throw error;
        }
      }
    } finally {
      this.rearmPollIfIdle(entry);
    }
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
      this.clearInvalidationTimer(entry);
      entry.pendingInvalidation = false;
      for (const controller of entry.controllers) controller.abort();
      entry.controllers.clear();
    }
    this.listeners.clear();
  }

  /** Reset every registered entry to its pristine idle state (sign-out /
   * auth-epoch change): bump each entry's read epoch so in-flight reads and
   * their `fail` builders go stale, abort all controllers, drop cached
   * server data/ETags/errors and every optimistic overlay (plus its
   * mutation-id index), and publish only entries whose cached state actually
   * changed. Entries still held by a consumer get one 0-delay trailing fresh
   * read so the post-sign-in state loads without a page reload; refcount-0
   * entries stay idle until re-retained.
   *
   * `options.revalidate` defaults to `true` (cookie-bind / token-swap epochs
   * that must refresh mounted views). Pass `false` for a real sign-out
   * (`AuthEpochReason "signed_out"`): the wipe is identical but the store
   * enters the explicit `suspended` ADT state — NO 0ms timer and NO kick is
   * armed even for `refcount > 0` entries, and every scheduling/fetch entry
   * point (including settlements of the reads this wipe just aborted) is
   * gated until a fresh session mounts (`retain` at total refcount 0),
   * `resume()`, or another `revalidate: true` epoch. This permanently
   * closes the late-cleanup race: the old 0ms tick could fire before React
   * released the retained consumer and a cookie-authenticated 200 repopulated
   * the wiped snapshot, and a cancelled `kick()`/`pollTick()` settling or a
   * hidden-tab `visibilitychange` back to visible could re-arm the 5s poll
   * and do the same. */
  resetData(options?: { revalidate?: boolean }): void {
    const revalidate = options?.revalidate ?? true;
    // R3 R2-1: advance the React-visible reset epoch for EVERY reset, before
    // the entry loop. Components reading useStoreResetCount drop epoch-scoped
    // local caches on the resulting notification even when this wipe changes
    // no entry snapshot (all entries idle/null).
    this._resetCount += 1;
    // Enter suspension for a real sign-out; a revalidating epoch (token swap /
    // cookie bind) clears any prior suspension so the trailing read runs.
    this.suspended = !revalidate;
    for (const entry of this.entries.values()) {
      // A custom-loader hydration thunk paints a seed into `server` while
      // `hasServer` stays false and status stays idle (it is not reconciled
      // truth); the wipe must still rebuild/publish so that paint cannot
      // survive the sign-out and be repainted by the next session.
      const hadPaintSeed = entry.load !== null && !entry.hasServer && entry.server !== undefined;
      const cachedChanged =
        entry.hasServer ||
        entry.error !== null ||
        entry.status !== "idle" ||
        entry.etag !== null ||
        entry.updatedAt !== null ||
        entry.mutations.length > 0 ||
        hadPaintSeed;

      entry.readSeq += 1;
      for (const controller of entry.controllers) controller.abort();
      entry.controllers.clear();
      entry.activeRead = null;
      entry.pendingInvalidation = false;
      this.clearPollTimer(entry);
      this.clearInvalidationTimer(entry);
      entry.lastInvalidationAt = null;

      for (const mutation of entry.mutations) this.mutationsById.delete(mutation.id);
      entry.mutations = [];

      entry.server = undefined;
      entry.hasServer = false;
      entry.etag = null;
      entry.updatedAt = null;
      entry.error = null;
      entry.status = "idle";

      if (cachedChanged) this.bump(entry);

      // Only the revalidating epoch reasons (token swap / cookie bind) arm
      // the 0ms trailing read. A sign-out wipe (revalidate:false) leaves
      // the retained entry timer-less and the whole store suspended: a
      // delayed React cleanup, a settling aborted read, or a visibility
      // return must not be able to trigger a cookie-authenticated Home read
      // that repopulates the snapshot after the wipe. The callback re-checks
      // the ADT state because a later sign-out / dispose may have raced the
      // deferred tick.
      if (revalidate && entry.refcount > 0) {
        entry.pollTimer = this.setTimer(() => {
          entry.pollTimer = undefined;
          if (!this.disposed && !this.suspended && entry.refcount > 0) {
            this.kick(entry, true);
          }
        }, 0);
      }
    }
    // R3 R2-1: one unconditional listener notification after the whole wipe.
    // Per-entry `bump`s already notified for changed entries; this final
    // ping guarantees reset-count subscribers (and any external store whose
    // snapshot did not change) observe the new resetCount even when every
    // entry was null/unchanged and zero bumps fired.
    this.notifyListeners();
  }

  /** Notify every subscriber without bumping any entry revision or rebuilding
   *  a snapshot. Used by `resetData`'s epoch advance so `useStoreResetCount`
   *  observes the new epoch on wipes that publish no entry change. */
  private notifyListeners(): void {
    for (const listener of [...this.listeners]) listener();
  }

  /** Leave the signed-out `suspended` state and immediately revalidate every
   * entry still held by a consumer. This is the explicit recovery path for
   * hosts that know a fresh authenticated session is mounted without going
   * through a new `retain` (the retain-at-total-zero transition and a
   * `resetData({ revalidate: true })` clear suspension as well). No-op when
   * the store is disposed or was never suspended. */
  resume(): void {
    if (this.disposed || !this.suspended) return;
    this.suspended = false;
    for (const entry of this.entries.values()) {
      if (entry.refcount > 0) this.kick(entry, true);
    }
  }

  // ---- internals -------------------------------------------------------

  private requireEntry(url: string): Entry<TTopic> {
    const entry = this.entries.get(url);
    if (!entry) throw new Error(`ResourceStore: unregistered resource ${url}`);
    return entry;
  }

  private activeEntries(): Entry<TTopic>[] {
    return [...this.entries.values()].filter((entry) => entry.refcount > 0);
  }

  /** Sum of every entry's claim count — the registry-wide consumer total
   * used by the R5 suspended→active retain transition. */
  private totalRefcount(): number {
    let total = 0;
    for (const entry of this.entries.values()) total += entry.refcount;
    return total;
  }

  private effectiveData(entry: Entry<TTopic>): unknown {
    // `?? null` keeps the reset/idle snapshot's `data` exactly `null` even
    // though the internal server slot is `undefined` (the reset marker).
    let data: unknown = entry.server ?? null;
    for (const mutation of entry.mutations) data = mutation.apply(data);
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
    for (const listener of [...this.listeners]) listener();
  }

  private pollDelay(entry: Entry<TTopic>): number | null {
    if (!this.visible) {
      // Hidden: the SSE stream is the freshest signal; with it healthy the
      // poll loop pauses entirely.
      return this.sseConnected ? null : entry.hiddenIntervalMs;
    }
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

  /** Re-arm the routine poll timer when the entry is idle and still wanted.
   * Idempotent: `schedulePoll` clears any existing timer first, and every
   * guard mirrors the poll/kick settlement blocks. Called when a direct
   * `refresh()` or `commitMutation()` read — which may have superseded a
   * poll tick — settles (issue #484 item 6). */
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

  /** Bounded LRU reclaim (issue #484 item 1). While the registry exceeds
   * `maxEntries`, evict the oldest entry that has no claims and is not
   * pinned. `lastUsed` is the injected clock; Map insertion order is the
   * deterministic tie-break when timestamps are equal (manual clocks in
   * tests often do not advance between registrations). If every entry is
   * pinned or retained, no victim exists and the cap is exceeded safely.
   *
   * `protectedKey` is the key of an entry being registered in the same
   * call (A1, Wave 6 Slice 2): it is skipped as a victim even though its
   * refcount is still 0, so a brand-new entry can never evict itself
   * before its hook's immediate `retain()` runs. Release-driven sweeps
   * pass no protected key and reclaim normally. */
  private enforceCapacity(protectedKey?: string): void {
    const cap = this.maxEntries;
    if (cap === null) return;
    while (this.entries.size > cap) {
      let victim: Entry<TTopic> | null = null;
      for (const candidate of this.entries.values()) {
        if (candidate.url === protectedKey) continue;
        if (candidate.refcount !== 0 || candidate.pinned) continue;
        if (!victim || candidate.lastUsed < victim.lastUsed) victim = candidate;
      }
      if (!victim) break;
      this.evictEntry(victim);
    }
  }

  /** Drop one entry completely: timers, in-flight controllers (with the
   * read epoch bumped so an abort-ignoring reader cannot fold later),
   * mutation index and topic-index membership. */
  private evictEntry(entry: Entry<TTopic>): void {
    this.clearPollTimer(entry);
    this.clearInvalidationTimer(entry);
    entry.pendingInvalidation = false;
    entry.readSeq += 1;
    for (const controller of entry.controllers) controller.abort();
    entry.controllers.clear();
    entry.activeRead = null;
    for (const mutation of entry.mutations) this.mutationsById.delete(mutation.id);
    entry.mutations = [];
    for (const [topic, urls] of this.topicIndex) {
      urls.delete(entry.url);
      if (urls.size === 0) this.topicIndex.delete(topic);
    }
    this.entries.delete(entry.url);
  }

  private async pollTick(entry: Entry<TTopic>): Promise<void> {
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    if (entry.activeRead !== null) {
      // A fresh commit or SSE/visibility read is already in flight. Starting
      // a routine max-age poll now would supersede (and abort) that read via
      // the per-entry sequence token — the exact cancelled-reconciliation
      // race. Skip this tick and re-arm the loop for the next cadence.
      if (
        !this.disposed &&
        !this.suspended &&
        entry.refcount > 0 &&
        entry.pollTimer === undefined
      ) {
        this.schedulePoll(entry);
      }
      return;
    }
    let outcome: ReadOutcome<unknown> | null = null;
    try {
      outcome = await this.readEntryOutcome(entry, { fresh: false, quiet: false });
    } catch {
      // A genuine HTTP/network failure rejects after the error is recorded on
      // the snapshot; `outcome` stays null so the retry poll loop keeps going.
    }
    // R6 P2-1: the awaited poll may have been cancelled by a sign-out wipe
    // and settle only AFTER `resume()` has started the recovery fresh read.
    // Its settlement is then `superseded` (or `suspended`/`disposed`), the
    // recovery read may still own the active slot, or a coalesced burst flag
    // may be pending — in every such case re-arming here would install a
    // COMPETING 5s poll timer. Only a clean `ok` outcome or a thrown genuine
    // failure (`outcome === null`) re-arms the loop.
    if (
      !this.disposed &&
      !this.suspended &&
      entry.refcount > 0 &&
      entry.pollTimer === undefined &&
      entry.activeRead === null &&
      !entry.pendingInvalidation &&
      (outcome === null || outcome.kind === "ok")
    ) {
      this.schedulePoll(entry);
    }
  }

  /** Immediate read for a retain, visibility/SSE transition or topic
   * invalidation; the polling loop is rescheduled when the read settles.
   *
   * Burst coalescing (R2 P1-2): when a fresh invalidation arrives while a
   * FRESH read is already in flight, the frame sets `pendingInvalidation`
   * and returns WITHOUT aborting or superseding the active read — a burst of
   * SSE frames used to cancel the in-flight read on every frame and start a
   * competing one, starving the queue. The active read's `finally` emits one
   * trailing fresh read (microtask-deferred so the whole burst collapses
   * onto the flag). A non-fresh routine poll still in flight is superseded
   * once via the normal sequence path. */
  private kick(entry: Entry<TTopic>, fresh: boolean): void {
    if (this.disposed || this.suspended || entry.refcount <= 0) return;
    if (!entry.hasServer && entry.status !== "loading") {
      entry.status = "loading";
      this.bump(entry);
      // R6 P1 (Codex R5 sole remaining P1): the `"loading"` bump synchronously
      // notifies every subscriber. A subscriber can re-enter the store and
      // sign out (`resetData({ revalidate: false })` -> suspended), dispose
      // the store, or release the last claim DURING that notification. The
      // post-bump ADT/refcount re-check aborts this kick BEFORE touching
      // `pendingInvalidation` or calling `readEntryOutcome`, so the re-entrant
      // sign-out cannot still start the cookie-authenticated Home read.
      if (this.disposed || this.suspended || entry.refcount <= 0) return;
    }
    if (fresh && entry.activeRead !== null && entry.activeRead.fresh) {
      entry.pendingInvalidation = true;
      return;
    }
    void this.readEntryOutcome(entry, { fresh, quiet: false })
      .catch(() => undefined)
      .finally(() => {
        // R5 ADT: a kick whose read was cancelled by the sign-out wipe
        // settles here; the suspended gate prevents its finally from
        // re-arming the 5s poll (the Codex R4 residual path).
        if (
          !this.disposed &&
          !this.suspended &&
          entry.refcount > 0 &&
          entry.pollTimer === undefined &&
          !entry.pendingInvalidation &&
          entry.activeRead === null
        ) {
          this.schedulePoll(entry);
        }
      });
  }

  /** Perform one validated read and fold the result into the entry,
   * returning a typed arbitration [`ReadOutcome`]. `quiet` suppresses
   * snapshot notifications (used by commit's atomic reconcile).
   *
   * Overlapping reads are ordered by a per-entry monotonic sequence token:
   * each read captures `seq` at start, a newer read supersedes older ones
   * (their controllers are aborted), and [`Validated.read`] receives
   * `isCurrent` so a stale read fails BEFORE touching the shared ETag/kept
   * map. The fold below re-checks the token (and `disposed`) after the
   * await as a second guard for fetch implementations that ignore abort.
   * Superseded/disposed reads settle as outcomes and never restore stale
   * data, ETags or errors; genuine HTTP failures are recorded and rethrown.
   *
   * The read registers itself as `entry.activeRead` (with its outcome
   * promise) so callers racing it can join the newest fresh read and so
   * periodic polls can skip while a reconciliation is in flight. The
   * registration is cleared in `finally` only when the entry still points
   * at this exact sequence; a newer read has since replaced it. */
  private readEntryOutcome<T = unknown>(
    entry: Entry<TTopic>,
    options: { fresh: boolean; quiet: boolean },
  ): Promise<ReadOutcome<T>> {
    if (this.disposed) return Promise.resolve({ kind: "disposed" });
    // R6: while suspended (post-sign-out) no read may start — do not mutate
    // `readSeq`, register an `activeRead`, create a controller, or fetch.
    if (this.suspended) return Promise.resolve({ kind: "suspended" });
    // P2-1 (R2): remember the claim state at launch. An explicit
    // `refresh(key)` on a registered UNRETAINED custom-load entry must work
    // with a bare `new ResourceStore()` (no reader); such a read stays
    // current on seq/aliveness alone. A read launched while retained stays
    // terminal when its final release drops refcount to 0 (the A2 guard).
    const startedRetained = entry.refcount > 0;
    const seq = (entry.readSeq += 1);
    const controller = new AbortController();
    entry.controllers.add(controller);
    // Supersede every earlier read still in flight for this entry. Their
    // sequence is stale and aborting the signal makes real fetches fail
    // fast; the seq guard protects the fold regardless.
    for (const prior of entry.controllers) {
      if (prior !== controller) prior.abort();
    }
    // A read is current only while it owns the latest sequence and its
    // entry still has a consumer WHEN IT STARTED RETAINED. A final
    // `release()` at refcount 0 is terminal (A2, Wave 6 Slice 2): it aborts
    // the controllers but does not bump readSeq, so without the refcount
    // clause an abort-ignoring reader settling after release would still
    // pass this predicate and run the injected `fail` builder — including
    // the app's 401 unauthorized sync.
    const isCurrent = (): boolean =>
      !this.disposed &&
      !this.suspended &&
      entry.readSeq === seq &&
      (!startedRetained || entry.refcount > 0);
    const signal = options.fresh ? this.markFreshMarker(controller.signal) : controller.signal;

    // R3 R2-6: publish the active-read slot BEFORE the async IIFE starts.
    // A loader that throws synchronously (or whose first synchronous step
    // rejects) runs the IIFE catch/finally while `entry.activeRead` already
    // owns this seq, so `wasActive` clears the slot and the kick/poll
    // settlement re-arms the retry loop. Assigning the slot only after the
    // IIFE expression left a stale non-null slot on a synchronous throw and
    // wedged the retry timer.
    const slot: ActiveRead = {
      seq,
      fresh: options.fresh,
      promise: null as unknown as Promise<ReadOutcome<unknown>>,
    };
    entry.activeRead = slot;

    const promise = (async (): Promise<ReadOutcome<T>> => {
      const reader = this.reader;
      // Custom-loader specs never touch the URL reader, so a store built
      // without one (`new ResourceStore()` + `{ key, load }`) is fully
      // functional for load-form entries. URL specs still require it.
      if (!entry.load && !reader) {
        throw new Error("ResourceStore: no reader configured");
      }
      try {
        // Custom-loader specs bypass the injected URL reader but run the
        // exact same fold/catch/finally lifecycle below: sequence, abort,
        // currentness, snapshot folding, error recording and active-read
        // arbitration are shared. The fresh signal is markFresh-wrapped
        // above exactly as for URL reads.
        const data = (
          entry.load
            ? await entry.load(signal)
            : await reader!.read(entry.url, entry.normalize, {
                signal,
                headers: this.headers(),
                fail: (status: number, detail: string) => {
                  // Epoch + terminal-release guard around the injected
                  // failure builder too: a reader that invokes `fail` after
                  // this read was superseded, after an auth-epoch reset, or
                  // after the last consumer released must not run the app's
                  // side effects (e.g. the 401 unauthorized sync). Throw
                  // AbortError so the catch folds the read as superseded.
                  if (!isCurrent()) {
                    throw abortError();
                  }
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
        // A 304 confirmation returns the SAME normalized object (the
        // injected reader's structural sharing), so `dataChanged` is false;
        // the confirmation still advances `updatedAt` and must publish so
        // views can refresh their "last updated" affordance (issue #484
        // item 2). The data/serverData references stay identical.
        const confirmedUnchanged = entry.hasServer && !dataChanged;
        const errorChanged = entry.error !== null;
        entry.server = data;
        entry.hasServer = true;
        entry.etag = etag;
        entry.updatedAt = this.now();
        entry.lastUsed = entry.updatedAt;
        entry.error = null;
        entry.status = "ready";
        if (!options.quiet && (dataChanged || errorChanged || confirmedUnchanged)) {
          this.bump(entry);
        }
        return { kind: "ok", data };
      } catch (error) {
        if (this.disposed) return { kind: "disposed" };
        if (this.suspended) return { kind: "suspended" };
        if (!isCurrent() || controller.signal.aborted || isAbortError(error)) {
          // A superseded read: leave the entry (and the reader's ETag map,
          // which Validated already guarded) untouched.
          return { kind: "superseded" };
        }
        const nextError = error instanceof Error ? error : new Error(String(error));
        const messageChanged = entry.error?.message !== nextError.message;
        entry.error = nextError;
        entry.status = entry.hasServer ? "ready" : "error";
        if (!options.quiet && messageChanged) this.bump(entry);
        throw nextError;
      } finally {
        entry.controllers.delete(controller);
        // R3 P1-2: only the read that still owns the active slot clears it
        // and may arm the coalesced trailing read. An ALREADY-SUPERSEDED
        // routine poll settling after the fresh replacement took the slot
        // (`wasActive === false`) must not touch `pendingInvalidation`: its
        // microtask used to run while the fresh read was still active and its
        // else branch unconditionally cleared the burst flag, so the fresh
        // read finished with no trailing read and the burst was discarded.
        const wasActive = entry.activeRead?.seq === seq;
        if (wasActive) entry.activeRead = null;
        if (wasActive && entry.pendingInvalidation) {
          // One trailing fresh read for the whole coalesced burst. The
          // microtask boundary lets every invalidation frame queued in the
          // same task collapse onto the flag; re-check liveness, the flag
          // and slot ownership (a newer direct read may have taken over).
          queueMicrotask(() => {
            // R5 ADT: a sign-out wipe (suspended) or release/dispose cancels
            // the coalesced trailing read; drop the burst flag and do not kick.
            if (this.disposed || this.suspended || entry.refcount <= 0) {
              entry.pendingInvalidation = false;
              return;
            }
            if (entry.pendingInvalidation && entry.activeRead === null) {
              entry.pendingInvalidation = false;
              // Route through the same throttle/gate path as a fresh frame:
              // with minInvalidationGapMs configured the trailing coalesced
              // read may be deferred to the gap boundary instead of firing
              // in this microtask.
              this.invalidateEntry(entry);
            }
            // If a fresh replacement still owns the slot, leave the flag
            // set: that active read's own finally arms the trailing microtask.
          });
        }
      }
    })();

    // The IIFE is created above; attach its outcome promise to the slot that
    // was already published before the IIFE ran (R3 R2-6).
    slot.promise = promise as Promise<ReadOutcome<unknown>>;
    return promise;
  }
}
