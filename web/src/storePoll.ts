// Unified polling hook for the app shell (Wave 6 Slice 2 / issue #484
// follow-up): every board poll now registers a CUSTOM-LOADER spec on the
// page-wide `appStore` singleton instead of running its own interval/
// visibility/SSE machinery in `api.ts`. The kernel
// (`framework/store.ts`) owns the read lifecycle — per-entry sequence
// epochs, abort controllers, dedupe/active-read arbitration, snapshot
// structural sharing, refcount retention, LRU, the visibility/SSE-aware
// scheduler, the suspended sign-out ADT and the fail-callback epoch guard —
// so this module is a thin React projection over `appStore`.
//
// The cadence stretch that used to live inside the deleted ad-hoc hook is
// the pure {@link resolveSseIntervalMs} helper below: a poll naming live
// topics runs its timer backstop `LIVE_STRETCH`× slower while the SSE
// stream is healthy (its events wake immediate fresh reads); `keepInterval`
// opts out (Core Lines' own minute fold must not stretch to four minutes).

import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";

import { appStore, ensureAppStoreBridge } from "./appStore.ts";
import { DEFAULT_POLL_INTERVAL_MS, type ResourceSnapshot } from "./framework/store.ts";
import type { LiveTopic } from "./stream.ts";

/** A poll with live topics stretches its timer backstop by this factor
 * while the SSE stream is healthy. */
export const LIVE_STRETCH = 4;

/** The minimum gap between two live-signal-driven reads in the legacy
 * ad-hoc hook. The unified kernel coalesces bursts through its
 * `pendingInvalidation` flag and per-entry active-read arbitration instead;
 * the constant remains as the documented cadence contract and is pinned by
 * the cadence tests. */
export const LIVE_MIN_GAP_MS = 750;

/** The `checked` projection refreshes `checkedAt` at least this often even
 * when every answer is an unchanged 304 confirmation. */
export const CHECKED_AT_INTERVAL_MS = 30_000;

/** The poll result shape every board view already consumes (identical to
 * the legacy `api.ts` `PollResult<T>`). `checkedAt` is the last emitted
 * answer time and is only maintained for polls passing `checked: true`. */
export interface PollResult<T> {
  data: T | null;
  error: string | null;
  /** When the last answer arrived, a "not modified" one included: the
   * data held then. Kept only for a poll that asks (`checked`); null
   * before the first settled answer. */
  checkedAt?: number | null;
}

/** Options for {@link useStorePoll}. Structurally identical to the legacy
 * `PollOptions<T>` so the 21 migrated call sites keep their arguments. */
export interface StorePollOptions<T> {
  /** Keep `checkedAt`: a view that says how fresh its data is. Its owner
   * renders again on data changes / first answer / the 30 s throttle; the
   * others do not ask and stay memoized across 304-only ticks. */
  checked?: boolean;
  /** The live topics (`stream.ts` `topicsOf`) that make this read stale:
   * a signal of one invalidates the registered entry and reads it again at
   * once (fresh), and while the stream is live the timer backstop stretches
   * by {@link LIVE_STRETCH} unless `keepInterval` is set. */
  live?: readonly LiveTopic[];
  /** Keep `intervalMs` as the timer backstop even while the stream is live
   * (do not apply {@link LIVE_STRETCH}). Use for a poll whose own cadence
   * must not stretch: Core Lines' 60 s fold would otherwise become a
   * 4-minute backstop while the stream is healthy (ADR-003 Finding 6).
   * Live-driven reads are unaffected. */
  keepInterval?: boolean;
  /** Optional synchronous hydrate thunk for instant first paint and
   * tab/key-switch paint. Evaluated only at first registration of the key
   * while idle and the store is not suspended; the seed is a paint value,
   * not reconciled server truth, and is cleared by `resetData`. */
  initial?: () => T | null;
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

/** Input to the pure `checkedAt` emission decision. */
export interface CheckedAtDecision {
  checked: boolean;
  /** The projected data reference changed since the last projection. */
  dataChanged: boolean;
  /** This is the first real settled fold for the key (a non-null
   * `updatedAt` past the registration seed). */
  firstSettled: boolean;
  /** Injected/real clock time for the decision. */
  now: number;
  /** The last emitted `checkedAt`, or null before the first emission. */
  lastEmittedAt: number | null;
}

/** Decide the next `checkedAt` value. For unchecked polls the value is
 * always null. For checked polls a new timestamp is emitted on a data
 * change, on the first settled answer, or once at least
 * {@link CHECKED_AT_INTERVAL_MS} has elapsed since the previous emission;
 * otherwise the previous timestamp is retained so the projected result
 * stays referentially stable across 304-only ticks. */
export function nextCheckedAt(decision: CheckedAtDecision): number | null {
  if (!decision.checked) return null;
  if (
    decision.dataChanged ||
    decision.firstSettled ||
    decision.lastEmittedAt === null ||
    decision.now - decision.lastEmittedAt >= CHECKED_AT_INTERVAL_MS
  ) {
    return decision.now;
  }
  return decision.lastEmittedAt;
}

/** The memoized projection cache for one hook instance. The cache is keyed
 * by (key, checked, snapshot revision): the store replaces its snapshot
 * only per revision, so a repeated getter call with the same revision
 * returns the exact same `PollResult` object — which is what lets
 * `useSyncExternalStore` bail out on 304 `updatedAt`-only ticks. */
interface PollProjection<T> {
  key: string;
  checked: boolean;
  revision: number;
  data: T | null;
  error: string | null;
  checkedAt: number | null;
  result: PollResult<T>;
}

/** Project a store snapshot into the stable `PollResult` for a hook.
 * Returns the previous cache object (and therefore the same result
 * reference) whenever the projected fields are unchanged. */
function projectPollResult<T>(
  key: string,
  checked: boolean,
  snapshot: ResourceSnapshot<T>,
  cache: PollProjection<T> | null,
  now: number,
): PollProjection<T> {
  const data = snapshot.data;
  const error = snapshot.error?.message ?? null;

  if (
    cache &&
    cache.key === key &&
    cache.checked === checked &&
    cache.revision === snapshot.revision
  ) {
    return cache;
  }

  // A new key (dynamic key switch) or a checked-mode change starts a fresh
  // projection: the old key's checkedAt must not leak onto the new key.
  if (!cache || cache.key !== key || cache.checked !== checked) {
    const result: PollResult<T> = { data, error, checkedAt: null };
    return {
      key,
      checked,
      revision: snapshot.revision,
      data,
      error,
      checkedAt: null,
      result,
    };
  }

  const dataChanged = !Object.is(cache.data, data);
  const firstSettled =
    cache.checkedAt === null && snapshot.revision > 0 && snapshot.updatedAt !== null;
  const checkedAt = nextCheckedAt({
    checked,
    dataChanged,
    firstSettled,
    now,
    lastEmittedAt: cache.checkedAt,
  });

  // Reuse the previous result object when every projected field is equal;
  // this is the no-rerender-on-304-only-ticks guarantee.
  if (
    Object.is(cache.data, data) &&
    cache.error === error &&
    cache.checkedAt === checkedAt
  ) {
    return cache;
  }

  const result: PollResult<T> = {
    data,
    error,
    checkedAt: checked ? checkedAt : null,
  };
  return {
    key,
    checked,
    revision: snapshot.revision,
    data,
    error,
    checkedAt,
    result,
  };
}

/**
 * Poll a custom loader through the unified `appStore` kernel.
 *
 * The call shape matches the legacy board-poll hook exactly: `key` is the
 * registry key (dynamic keys such as `` `cost-${picked}` `` are supported),
 * `load` is the fetcher receiving the read's `AbortSignal`, `intervalMs`
 * is the visible/disconnected backstop (default 2000 ms), and `options`
 * carries `checked` / `live` / `keepInterval` / `initial`.
 *
 * Registration happens during render BEFORE the external-store snapshot is
 * read, so a key switch paints the new key's cached/hydrated state on the
 * first render (no stale-key flash); the retain effect claims the key for
 * the mounted lifetime and its cleanup releases it (the kernel aborts the
 * entry's reads and may LRU-evict it at refcount 0). Only `key`,
 * `intervalMs`, the resolved SSE interval and the topic set reconfigure the
 * entry; an inline `load` lambda identity never restarts a read because the
 * loader is reached through a stable ref delegate.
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

  // Stable delegate: callers may pass an inline arrow that closes over
  // changing props (e.g. `(signal) => fetchCost(picked, signal)`); the
  // kernel stores this stable callback and always invokes the newest load
  // through the ref, so loader identity never re-registers a read loop.
  const loadRef = useRef(load);
  loadRef.current = load;
  const stableLoad = useCallback(
    (signal: AbortSignal): Promise<T> => loadRef.current(signal),
    [],
  );

  const checked = options.checked === true;
  const keepInterval = options.keepInterval === true;
  const liveTopics = options.live;
  const sseIntervalMs = resolveSseIntervalMs(
    intervalMs,
    (liveTopics?.length ?? 0) > 0,
    keepInterval,
  );

  // Render-phase registration/live update. The load-form spec carries the
  // thunk hydration; the kernel evaluates it only on first creation.
  appStore.register<T>({
    key,
    load: stableLoad,
    topics: liveTopics,
    intervalMs,
    liveIntervalMs: sseIntervalMs,
    initial: options.initial,
  });

  const projectionRef = useRef<PollProjection<T> | null>(null);
  const getSnapshot = useCallback((): PollResult<T> => {
    const snapshot = appStore.getSnapshot<T>(key);
    const projection = projectPollResult(
      key,
      checked,
      snapshot,
      projectionRef.current,
      Date.now(),
    );
    projectionRef.current = projection;
    return projection.result;
  }, [key, checked]);

  const subscribe = useCallback(
    (onChange: () => void) => appStore.subscribe(onChange),
    [],
  );

  // Claim the entry for this component's lifetime; the returned release is
  // the effect cleanup. Key changes release the old key and retain the new.
  useEffect(() => appStore.retain(key), [key]);

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}
