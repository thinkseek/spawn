// Unified polling hook for the app shell (Wave 6 Slice 2 / issue #484,
// hardened in PR #506 Round 2): every board poll now registers a
// CUSTOM-LOADER spec on the page-wide `appStore` singleton instead of
// running its own interval/visibility/SSE machinery in `api.ts`. The kernel
// (`framework/store.ts`) owns the read lifecycle — per-entry sequence
// epochs, abort controllers, dedupe/active-read arbitration, snapshot
// structural sharing, refcount retention, LRU, the visibility/SSE-aware
// scheduler with the 750 ms invalidation gap, the suspended sign-out ADT
// and the fail-callback epoch guard — so this module is a thin React
// projection over `appStore`.
//
// Round 2 surgical closures (Codex R1 P1-1..P1-5):
//  - Every hook key is namespaced as `poll:<key>` (`pollStoreKey`) so a
//    custom-loader poll can never share a registry key with a URL-backed
//    resource (`/api/home`, `/api/tasks/<n>/gate`) or with another hook's
//    raw key; App additionally prefixes session keys with `session:`.
//  - Registration + retain happen ONLY in a commit-phase effect,
//    synchronously back-to-back (register then retain), so a render that
//    Suspense discards can never leave a ghost registration/claim and the
//    new entry is retained before any LRU sweep can reclaim it. The newest
//    loader closure reaches the kernel through a mutable holder that is
//    updated by a second commit effect — never via a render-phase ref write.
//  - The first paint before the commit effect is a PURE memoized synthetic
//    idle snapshot (seed thunk evaluated at most once per key); the getter
//    never mutates the store or reads a stale key.
//  - `checkedAt` is driven solely by NEW non-null server confirmations
//    (`snapshot.updatedAt` changes): loading revisions, paint seeds and
//    failed requests never advance it; the projection getter stays clock-free.
//
// The cadence stretch that used to live inside the deleted ad-hoc hook is
// the pure {@link resolveSseIntervalMs} helper below: a poll naming live
// topics runs its timer backstop `LIVE_STRETCH`× slower while the SSE
// stream is healthy (its events wake immediate fresh reads); `keepInterval`
// opts out (Core Lines' own minute fold must not stretch to four minutes).
// The 750 ms invalidation gap constant is canonical in `appStore.ts` (where
// the singleton is wired with `minInvalidationGapMs`) and re-exported here
// for the cadence contract and tests.

import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";

import { appStore, ensureAppStoreBridge } from "./appStore.ts";
import { DEFAULT_POLL_INTERVAL_MS, type ResourceSnapshot } from "./framework/store.ts";
import type { LiveTopic } from "./stream.ts";

export { LIVE_MIN_GAP_MS } from "./appStore.ts";

/** A poll with live topics stretches its timer backstop by this factor
 * while the SSE stream is healthy. */
export const LIVE_STRETCH = 4;

/** The `checked` projection refreshes `checkedAt` at least this often even
 * when every answer is an unchanged 304 confirmation. */
export const CHECKED_AT_INTERVAL_MS = 30_000;

/** Namespace a hook's raw key inside the shared registry. Hook keys become
 * `poll:<raw>` while URL-backed resources keep their path keys (`/api/...`),
 * so the two source kinds can never collide; the kernel additionally throws
 * on a same-key source-kind switch as a defense-in-depth tooth. */
export function pollStoreKey(key: string): string {
  return `poll:${key}`;
}

/** How fresh one board's read is (issue #622): this module's alone, apart
 * from the live stream's health (stream.ts `TransportHealth`). A read that
 * failed is that board's to say where it is drawn; it never says the
 * server is out of reach.
 * - `pending`: nothing read yet;
 * - `live_fresh`: the server confirmed what is shown (since `confirmedAtMs`,
 *   kept across "not modified" answers so they do not re-render);
 * - `stale_cached`: a copy painted before any answer of this page (a seed),
 *   never confirmed yet (`lastConfirmedAtMs` null);
 * - `subscription_failed`: the last read failed (`reason`); what is shown,
 *   if anything, is the copy confirmed at `lastConfirmedAtMs`. */
export type ResourceFreshness =
  | { readonly kind: "pending" }
  | { readonly kind: "live_fresh"; readonly confirmedAtMs: number }
  | { readonly kind: "stale_cached"; readonly lastConfirmedAtMs: number | null }
  | { readonly kind: "subscription_failed"; readonly reason: string; readonly lastConfirmedAtMs: number | null };

const PENDING: ResourceFreshness = { kind: "pending" };

/** The next freshness of a read: `previous` itself (the same object) when
 * nothing it says changed, so a "not modified" answer re-renders nothing. */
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
  if (read.hasData) {
    return previous?.kind === "stale_cached" ? previous : { kind: "stale_cached", lastConfirmedAtMs: null };
  }
  return previous?.kind === "pending" ? previous : PENDING;
}

/** The poll result shape every board view already consumes (identical to
 * the legacy `api.ts` `PollResult<T>`). `checkedAt` is the last real server
 * confirmation time and is only maintained for polls passing `checked: true`. */
export interface PollResult<T> {
  data: T | null;
  error: string | null;
  /** How fresh this read is ([`ResourceFreshness`]); every `useStorePoll`
   * result carries it (a result assembled by hand may not). */
  freshness?: ResourceFreshness;
  /** When the last confirmed answer arrived (its `updatedAt`), a "not
   * modified" one included. Kept only for a poll that asks (`checked`);
   * null before the first settled confirmation and never moved by loading
   * revisions, paint seeds or failed requests. */
  checkedAt?: number | null;
}

/** Options for {@link useStorePoll}. Structurally identical to the legacy
 * `PollOptions<T>` so the 21 migrated call sites keep their arguments. */
export interface StorePollOptions<T> {
  /** Keep `checkedAt`: a view that says how fresh its data is. Its owner
   * renders again on data changes / first confirmation / the 30 s throttle;
   * the others do not ask and stay memoized across 304-only ticks. */
  checked?: boolean;
  /** The live topics (`stream.ts` `topicsOf`) that make this read stale:
   * a signal of one invalidates the registered entry and reads it again at
   * once (fresh, subject to the singleton's 750 ms gap), and while the
   * stream is live the timer backstop stretches by {@link LIVE_STRETCH}
   * unless `keepInterval` is set. */
  live?: readonly LiveTopic[];
  /** Keep `intervalMs` as the timer backstop even while the stream is live
   * (do not apply {@link LIVE_STRETCH}). Use for a poll whose own cadence
   * must not stretch: Core Lines' 60 s fold would otherwise become a
   * 4-minute backstop while the stream is healthy (ADR-003 Finding 6).
   * Live-driven reads are unaffected. */
  keepInterval?: boolean;
  /** Optional synchronous hydrate thunk for instant first paint and
   * tab/key-switch paint. Evaluated at most once per hook key (memoized for
   * both the pure pre-commit paint and the kernel's register seed); the
   * seed is a paint value, not reconciled server truth, and is cleared by
   * `resetData`. */
  initial?: () => T | null;
  /** Read at all (default `true`). A disabled poll registers nothing, so it
   * starts no timer and sends no read: it shows what the store already
   * holds for its key, else its `initial` paint. */
  enabled?: boolean;
}

/** Pure cadence decision: the interval the kernel's poll timer uses while
 * the SSE stream is connected. A poll with live topics and no
 * `keepInterval` opt-out stretches by {@link LIVE_STRETCH}; every other
 * poll keeps its plain interval. This is the exact replacement for the
 * legacy `backstopTickSkipped` stretch rule expressed as a delay. */
export function resolveSseIntervalMs(
  intervalMs: number,
  hasLiveTopics: boolean,
  keepInterval: boolean,
): number {
  return hasLiveTopics && !keepInterval ? intervalMs * LIVE_STRETCH : intervalMs;
}

/** Input to the pure `checkedAt` emission decision (PR #506 R2 P1-5).
 * `checkedAt` is driven ONLY by real server confirmations: the snapshot's
 * non-null `updatedAt` must be a new value the projection has not observed
 * before. Loading revisions and paint seeds carry `updatedAt === null`;
 * failed requests leave the previous `updatedAt` untouched. */
export interface CheckedAtDecision {
  checked: boolean;
  /** Current snapshot confirmation timestamp (`ResourceSnapshot.updatedAt`);
   * null for loading / paint-seed / failed revisions. */
  updatedAt: number | null;
  /** The previous projection's last observed confirmation timestamp. */
  lastUpdatedAt: number | null;
  /** The projected data reference changed since the last projection. */
  dataChanged: boolean;
  /** The last emitted `checkedAt`, or null before the first emission. */
  lastCheckedAt: number | null;
}

/** Decide the next `checkedAt` value. For unchecked polls the value is
 * always null. For checked polls the clock advances to a NEW server
 * confirmation timestamp only when there is no previous emission, the data
 * changed, or at least {@link CHECKED_AT_INTERVAL_MS} has elapsed since the
 * previous emission; otherwise the previous timestamp is retained so the
 * projected result stays referentially stable across 304-only ticks. */
export function nextCheckedAt(decision: CheckedAtDecision): number | null {
  if (!decision.checked) return null;
  if (
    decision.updatedAt === null ||
    decision.updatedAt === decision.lastUpdatedAt
  ) {
    return decision.lastCheckedAt;
  }
  if (
    decision.lastCheckedAt === null ||
    decision.dataChanged ||
    decision.updatedAt - decision.lastCheckedAt >= CHECKED_AT_INTERVAL_MS
  ) {
    return decision.updatedAt;
  }
  return decision.lastCheckedAt;
}

/** The memoized projection cache for one hook instance. The cache is keyed
 * by (storeKey, checked, reset epoch, snapshot revision): the store replaces
 * its snapshot only per revision, so a repeated getter call with the same
 * revision returns the exact same `PollResult` object — which is what lets
 * `useSyncExternalStore` bail out on 304 `updatedAt`-only ticks. The reset
 * epoch is part of the key because a `resetData()` wipes the kernel entry and
 * the replacement synthetic seed snapshot is again `revision: 0`; matching on
 * revision alone would fast-path the pre-reset projection (and its stale
 * seed) onto the first post-reset commit. */
interface PollProjection<T> {
  key: string;
  checked: boolean;
  /** `appStore.resetCount` epoch this projection was built in (R4 R3-1). */
  resetCount: number;
  revision: number;
  data: T | null;
  error: string | null;
  checkedAt: number | null;
  freshness: ResourceFreshness;
  /** Last snapshot `updatedAt` observed by this projection (P1-5). */
  lastUpdatedAt: number | null;
  result: PollResult<T>;
}

/** Project a store snapshot into the stable `PollResult` for a hook.
 * Returns the previous cache object (and therefore the same result
 * reference) whenever the projected fields are unchanged. */
function projectPollResult<T>(
  storeKey: string,
  checked: boolean,
  snapshot: ResourceSnapshot<T>,
  cache: PollProjection<T> | null,
  resetCount: number,
): PollProjection<T> {
  const data = snapshot.data;
  const error = snapshot.error?.message ?? null;

  if (
    cache &&
    cache.key === storeKey &&
    cache.checked === checked &&
    cache.resetCount === resetCount &&
    cache.revision === snapshot.revision &&
    Object.is(cache.data, data) &&
    cache.error === error &&
    cache.lastUpdatedAt === snapshot.updatedAt
  ) {
    return cache;
  }

  // A new key (dynamic key switch), a checked-mode change, or a reset epoch
  // starts a fresh projection: the old key's/epoch's checkedAt and seed must
  // not leak onto the new projection even when both snapshots are revision 0.
  if (
    !cache ||
    cache.key !== storeKey ||
    cache.checked !== checked ||
    cache.resetCount !== resetCount
  ) {
    const freshness = nextFreshness(null, {
      hasData: data !== null,
      dataChanged: true,
      error,
      updatedAt: snapshot.updatedAt,
    });
    const result: PollResult<T> = { data, error, checkedAt: null, freshness };
    return {
      key: storeKey,
      checked,
      resetCount,
      revision: snapshot.revision,
      data,
      error,
      checkedAt: null,
      freshness,
      lastUpdatedAt: snapshot.updatedAt,
      result,
    };
  }

  const dataChanged = !Object.is(cache.data, data);
  const freshness = nextFreshness(cache.freshness, {
    hasData: data !== null,
    dataChanged,
    error,
    updatedAt: snapshot.updatedAt,
  });
  const checkedAt = nextCheckedAt({
    checked,
    updatedAt: snapshot.updatedAt,
    lastUpdatedAt: cache.lastUpdatedAt,
    dataChanged,
    lastCheckedAt: cache.checkedAt,
  });

  // Reuse the previous result object when every PROJECTED field is equal;
  // the internal confirmation timestamp may advance on a 304-only tick and
  // is carried on the new cache entry without changing the PollResult. This
  // is the no-rerender-on-304-only-ticks guarantee.
  if (
    Object.is(cache.data, data) &&
    cache.error === error &&
    cache.checkedAt === checkedAt &&
    cache.freshness === freshness
  ) {
    return {
      ...cache,
      revision: snapshot.revision,
      lastUpdatedAt: snapshot.updatedAt,
      result: cache.result,
    };
  }

  const result: PollResult<T> = {
    data,
    error,
    checkedAt: checked ? checkedAt : null,
    freshness,
  };
  return {
    key: storeKey,
    checked,
    resetCount,
    revision: snapshot.revision,
    data,
    error,
    checkedAt,
    freshness,
    lastUpdatedAt: snapshot.updatedAt,
    result,
  };
}

/** Holder for the newest loader closure of one committed hook instance.
 * The kernel's registered delegate calls through `holder.load`; effect 2
 * mutates it on loader/cadence changes, so an inline load identity never
 * restarts a read loop and no ref is written during render. */
interface LoadHolder<T> {
  load: (signal: AbortSignal) => Promise<T>;
}

interface ActiveHolder<T> {
  storeKey: string;
  holder: LoadHolder<T>;
}

/**
 * Poll a custom loader through the unified `appStore` kernel.
 *
 * The call shape matches the legacy board-poll hook exactly: `key` is the
 * raw registry key (dynamic keys such as `` `cost-${picked}` `` are
 * supported and are namespaced to `poll:<key>` internally), `load` is the
 * fetcher receiving the read's `AbortSignal`, `intervalMs` is the
 * visible/disconnected backstop (default 2000 ms), and `options` carries
 * `checked` / `live` / `keepInterval` / `initial`.
 *
 * Lifecycle (PR #506 R2 P1-2 — no global mutation during render):
 *  - Render is pure with respect to the store: before the commit effect has
 *    registered `poll:<key>`, the getter projects a memoized synthetic idle
 *    snapshot carrying the one-time `initial` seed (and null while the
 *    store is suspended). No `register`, no ref load mutation, no clock
 *    read.
 *  - Effect 1 (`[storeKey]`) allocates the loader holder, publishes it in
 *    `activeHolderRef`, then SYNCHRONOUSLY registers the namespaced key
 *    with a delegate over the holder and immediately retains it (register
 *    → retain atomicity: the new entry is claimed before any LRU sweep or
 *    effect ordering gap). Its cleanup releases the claim and clears the
 *    active holder only when it still owns it.
 *  - Effect 2 (`[storeKey, load, intervalMs, sseIntervalMs, liveTopicsKey]`)
 *    propagates the newest loader and reconciles topics/cadence via a
 *    same-key re-register without restarting reads.
 *  - Key changes run the old cleanup (release + abort) before the new
 *    effect 1 registers the new namespaced key, so a dynamic switch paints
 *    the new key's seed/empty state with no stale flash.
 */
export function useStorePoll<T>(
  key: string,
  load: (signal: AbortSignal) => Promise<T>,
  intervalMs: number = DEFAULT_POLL_INTERVAL_MS,
  options: StorePollOptions<T> = {},
): PollResult<T> {
  // Idempotent: installs the live-stream/visibility/auth-epoch bridge on
  // the singleton (the module-scope install in appStore already runs for
  // every importer; this keeps the hook self-contained per the brief).
  ensureAppStoreBridge();

  const storeKey = pollStoreKey(key);
  const checked = options.checked === true;
  const keepInterval = options.keepInterval === true;
  const enabled = options.enabled !== false;
  const liveTopics = options.live;
  // Content key for the topic array: callers may pass inline array literals
  // with a fresh identity every render; only the joined content re-runs the
  // cadence/topic propagation effect.
  const liveTopicsKey = (liveTopics ?? []).join("\u0000");
  const sseIntervalMs = resolveSseIntervalMs(
    intervalMs,
    (liveTopics?.length ?? 0) > 0,
    keepInterval,
  );

  // R3 R2-1: per-KEY projection caches. A hook instance can render more than
  // one storeKey across a dynamic switch, and an uncommitted Suspense render
  // of a new key runs the getter before its Effect 1 prunes/registers. A
  // single shared cache let the discarded `poll:B` render overwrite mounted
  // `poll:A`'s projection (its checkedAt reset to null). The Map is keyed by
  // storeKey so each key's projection is isolated; Effect 1 prunes every key
  // but the committed one.
  const projectionRef = useRef(new Map<string, PollProjection<T>>());
  const activeHolderRef = useRef<ActiveHolder<T> | null>(null);
  // Memoized pure pre-commit seed snapshots keyed by storeKey AND the store
  // reset epoch. A cached seed is reused only while its resetCount equals
  // appStore.resetCount: a resetData() that wipes the seed source (and may
  // make the initial thunk return null) must never repaint a pre-reset seed.
  const syntheticRef = useRef(
    new Map<string, { resetCount: number; snapshot: ResourceSnapshot<T> }>(),
  );

  const getSyntheticSnapshot = (): ResourceSnapshot<T> => {
    const resetCount = appStore.resetCount;
    const cached = syntheticRef.current.get(storeKey);
    if (cached && cached.resetCount === resetCount) return cached.snapshot;
    // While signed-out/suspended the paint seed must not survive: the
    // synthetic first paint is null exactly like the wiped store snapshot.
    // `isSuspended` is the kernel's boolean getter (not a method).
    const seed = appStore.isSuspended ? null : options.initial ? options.initial() : null;
    const snapshot: ResourceSnapshot<T> = {
      url: storeKey,
      data: seed,
      serverData: null,
      status: "idle",
      error: null,
      etag: null,
      updatedAt: null,
      optimistic: false,
      revision: 0,
    };
    syntheticRef.current.set(storeKey, { resetCount, snapshot });
    return snapshot;
  };

  const getSnapshot = useCallback((): PollResult<T> => {
    // Once the commit effect registered the key, read the real kernel
    // snapshot; before commit (or for a render whose effect never ran,
    // e.g. a Suspense-discarded render) project the pure synthetic seed.
    const snapshot = appStore.has(storeKey)
      ? appStore.getSnapshot<T>(storeKey)
      : getSyntheticSnapshot();
    const cache = projectionRef.current.get(storeKey) ?? null;
    const projection = projectPollResult(
      storeKey,
      checked,
      snapshot,
      cache,
      appStore.resetCount,
    );
    projectionRef.current.set(storeKey, projection);
    return projection.result;
    // `getSyntheticSnapshot` is a per-render closure over stable refs and
    // the render's options; the memoized callback only needs the key and
    // checked flag.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, checked]);

  const subscribe = useCallback(
    (onChange: () => void) => appStore.subscribe(onChange),
    [],
  );

  // Effect 1: commit-phase registry ownership. All appStore mutation
  // (register + retain) lives here; nothing in the render body registers
  // or mutates a loader ref.
  useEffect(() => {
    if (!enabled) return undefined;
    // R3 R2-1: on commit of this key, drop every other key's per-instance
    // projection/seed cache. An uncommitted Suspense render of a sibling key
    // may have populated the Maps; the committed key is the only one this
    // hook instance owns now.
    for (const cachedKey of [...projectionRef.current.keys()]) {
      if (cachedKey !== storeKey) projectionRef.current.delete(cachedKey);
    }
    for (const cachedKey of [...syntheticRef.current.keys()]) {
      if (cachedKey !== storeKey) syntheticRef.current.delete(cachedKey);
    }
    const holder: LoadHolder<T> = { load };
    activeHolderRef.current = { storeKey, holder };
    appStore.register<T>({
      key: storeKey,
      load: (signal: AbortSignal) => holder.load(signal),
      topics: liveTopics,
      intervalMs,
      liveIntervalMs: sseIntervalMs,
      initial: () => {
        // Reuse the render-phase memoized seed ONLY when it was captured in
        // the current reset epoch and the store is not suspended. A seed
        // captured before a resetData() (or a suspended wipe) is stale:
        // re-evaluate the thunk against the current epoch / ADT state so the
        // kernel registers null (or the fresh seed), never the old paint.
        const cached = syntheticRef.current.get(storeKey);
        if (
          cached &&
          !appStore.isSuspended &&
          cached.resetCount === appStore.resetCount
        ) {
          return cached.snapshot.data as T | null;
        }
        return appStore.isSuspended ? null : options.initial ? options.initial() : null;
      },
    });
    // Synchronous atomic claim immediately after registration: the entry is
    // retained before React proceeds and before any capacity sweep.
    const release = appStore.retain(storeKey);
    return () => {
      if (activeHolderRef.current?.holder === holder) {
        activeHolderRef.current = null;
      }
      release();
    };
    // Only the namespaced key (and whether it reads) owns this effect's
    // lifecycle; loader/cadence freshness is propagated by effect 2.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, enabled]);

  // Effect 2: propagate the newest loader closure and reconcile topic
  // tags / cadence. The holder delegate means the registered entry's read
  // path always reaches the latest `load`; the same-key re-register is a
  // live spec update (no data reset, no read kick).
  useEffect(() => {
    const active = activeHolderRef.current;
    if (!active || active.storeKey !== storeKey) return;
    active.holder.load = load;
    appStore.register<T>({
      key: storeKey,
      load: (signal: AbortSignal) => active.holder.load(signal),
      topics: liveTopics,
      intervalMs,
      liveIntervalMs: sseIntervalMs,
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, load, intervalMs, sseIntervalMs, liveTopicsKey, enabled]);

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

/**
 * Subscribe a component to the page-wide store's reset epoch (PR #506 R3
 * R2-1/R2-5). The epoch advances once per `ResourceStore.resetData()` —
 * including wipes that published no entry snapshot change — and the store
 * notifies all subscribers unconditionally afterwards. Views use it to
 * epoch-gate component-local caches that must not survive an auth/reset
 * epoch (the scorecard's last-kept card, seen mission ids and picked
 * mission): when the epoch changes those derived values fall back to empty
 * until the new epoch's data arrives, with NO render-phase ref mutation.
 *
 * This adds no module boundary edge: it only calls the already-imported
 * `appStore.subscribe` / `appStore.resetCount` through the same
 * `useSyncExternalStore` kernel projection the poll hook uses.
 */
export function useStoreResetCount(): number {
  return useSyncExternalStore(
    (onChange: () => void) => appStore.subscribe(onChange),
    () => appStore.resetCount,
    () => appStore.resetCount,
  );
}
