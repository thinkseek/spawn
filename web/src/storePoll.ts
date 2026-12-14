import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";

import { appStore, ensureAppStoreBridge } from "./appStore.ts";
import { DEFAULT_POLL_INTERVAL_MS, type ResourceSnapshot } from "./framework/store.ts";
import type { LiveTopic } from "./stream.ts";

export { LIVE_MIN_GAP_MS } from "./appStore.ts";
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

const PENDING: ResourceFreshness = { kind: "pending" };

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
  return previous?.kind === "pending" ? previous : PENDING;
}

export interface PollResult<T> {
  data: T | null;
  error: string | null;
  freshness?: ResourceFreshness;
  checkedAt?: number | null;
}

export interface StorePollOptions<T> {
  checked?: boolean;
  live?: readonly LiveTopic[];
  keepInterval?: boolean;
  initial?: () => T | null;
  enabled?: boolean;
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

interface PollProjection<T> {
  key: string;
  checked: boolean;
  resetCount: number;
  revision: number;
  data: T | null;
  error: string | null;
  checkedAt: number | null;
  freshness: ResourceFreshness;
  lastUpdatedAt: number | null;
  result: PollResult<T>;
}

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
      result: { data, error, checkedAt: null, freshness },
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
    result: { data, error, checkedAt: checked ? checkedAt : null, freshness },
  };
}

interface LoadHolder<T> {
  load: (signal: AbortSignal) => Promise<T>;
}

export function useStorePoll<T>(
  key: string,
  load: (signal: AbortSignal) => Promise<T>,
  intervalMs: number = DEFAULT_POLL_INTERVAL_MS,
  options: StorePollOptions<T> = {},
): PollResult<T> {
  ensureAppStoreBridge();

  const storeKey = pollStoreKey(key);
  const checked = options.checked === true;
  const enabled = options.enabled !== false;
  const liveTopics = options.live;
  const liveTopicsKey = (liveTopics ?? []).join("\u0000");
  const sseIntervalMs = resolveSseIntervalMs(
    intervalMs,
    (liveTopics?.length ?? 0) > 0,
    options.keepInterval === true,
  );

  const projectionRef = useRef(new Map<string, PollProjection<T>>());
  const activeHolderRef = useRef<{ storeKey: string; holder: LoadHolder<T> } | null>(null);
  const syntheticRef = useRef(
    new Map<string, { resetCount: number; snapshot: ResourceSnapshot<T> }>(),
  );

  const getSyntheticSnapshot = (): ResourceSnapshot<T> => {
    const resetCount = appStore.resetCount;
    const cached = syntheticRef.current.get(storeKey);
    if (cached && cached.resetCount === resetCount) return cached.snapshot;
    const snapshot: ResourceSnapshot<T> = {
      url: storeKey,
      data: appStore.isSuspended ? null : options.initial ? options.initial() : null,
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
    const snapshot = appStore.has(storeKey)
      ? appStore.getSnapshot<T>(storeKey)
      : getSyntheticSnapshot();
    const projection = projectPollResult(
      storeKey,
      checked,
      snapshot,
      projectionRef.current.get(storeKey) ?? null,
      appStore.resetCount,
    );
    projectionRef.current.set(storeKey, projection);
    return projection.result;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, checked]);

  const subscribe = useCallback((onChange: () => void) => appStore.subscribe(onChange), []);

  useEffect(() => {
    if (!enabled) return undefined;
    for (const k of [...projectionRef.current.keys()])
      if (k !== storeKey) projectionRef.current.delete(k);
    for (const k of [...syntheticRef.current.keys()])
      if (k !== storeKey) syntheticRef.current.delete(k);
    const holder: LoadHolder<T> = { load };
    activeHolderRef.current = { storeKey, holder };
    appStore.register<T>({
      key: storeKey,
      load: (signal: AbortSignal) => holder.load(signal),
      topics: liveTopics,
      intervalMs,
      liveIntervalMs: sseIntervalMs,
      initial: () => {
        const cached = syntheticRef.current.get(storeKey);
        if (cached && !appStore.isSuspended && cached.resetCount === appStore.resetCount)
          return cached.snapshot.data as T | null;
        return appStore.isSuspended ? null : options.initial ? options.initial() : null;
      },
    });
    const release = appStore.retain(storeKey);
    return () => {
      if (activeHolderRef.current?.holder === holder) activeHolderRef.current = null;
      release();
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, enabled]);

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

export function useStoreResetCount(): number {
  return useSyncExternalStore(
    (onChange: () => void) => appStore.subscribe(onChange),
    () => appStore.resetCount,
    () => appStore.resetCount,
  );
}
