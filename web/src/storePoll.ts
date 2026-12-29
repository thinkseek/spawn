import { useCallback, useEffect, useRef, useSyncExternalStore } from "react";

import { appStore, ensureAppStoreBridge } from "./appStore.ts";
import {
  DEFAULT_POLL_INTERVAL_MS,
  nextCheckedAt,
  nextFreshness,
  pollStoreKey,
  resolveSseIntervalMs,
  type ResourceFreshness,
  type ResourceSnapshot,
} from "./framework/store.ts";
import type { LiveTopic } from "./stream.ts";

export { LIVE_MIN_GAP_MS } from "./appStore.ts";
export {
  LIVE_STRETCH,
  nextCheckedAt,
  pollStoreKey,
  resolveSseIntervalMs,
  type ResourceFreshness,
} from "./framework/store.ts";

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

const subscribeAppStoreReset = (onChange: () => void) => appStore.subscribeReset(onChange);

function projectPollResult<T>(
  key: string,
  checked: boolean,
  snapshot: ResourceSnapshot<T>,
  cache: PollProjection<T> | null,
  resetCount: number,
): PollProjection<T> {
  const { data, revision, updatedAt } = snapshot;
  const error = snapshot.error?.message ?? null;
  const sameScope = cache && cache.key === key && cache.checked === checked && cache.resetCount === resetCount;

  if (
    sameScope &&
    cache.revision === revision &&
    Object.is(cache.data, data) &&
    cache.error === error &&
    cache.lastUpdatedAt === updatedAt
  ) {
    return cache;
  }

  const dataChanged = !sameScope || !Object.is(cache.data, data);
  const freshness = nextFreshness(sameScope ? cache.freshness : null, {
    hasData: data !== null,
    dataChanged,
    error,
    updatedAt,
  });
  const checkedAt = sameScope
    ? nextCheckedAt({
        checked,
        updatedAt,
        lastUpdatedAt: cache.lastUpdatedAt,
        dataChanged,
        lastCheckedAt: cache.checkedAt,
      })
    : null;

  if (sameScope && !dataChanged && cache.error === error && cache.checkedAt === checkedAt && cache.freshness === freshness) {
    return { ...cache, revision, lastUpdatedAt: updatedAt };
  }

  return {
    key,
    checked,
    resetCount,
    revision,
    data,
    error,
    checkedAt,
    freshness,
    lastUpdatedAt: updatedAt,
    result: { data, error, checkedAt: sameScope && checked ? checkedAt : null, freshness },
  };
}

const pruneExcept = <V>(map: Map<string, V>, keep: string) => {
  for (const k of [...map.keys()]) if (k !== keep) map.delete(k);
};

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
  const specKey = `${intervalMs}\u0000${sseIntervalMs}\u0000${liveTopicsKey}`;

  const projectionRef = useRef(new Map<string, PollProjection<T>>());
  const activeHolderRef = useRef<{
    storeKey: string;
    specKey: string;
    holder: { load: (signal: AbortSignal) => Promise<T> };
  } | null>(null);
  const syntheticRef = useRef(new Map<string, { resetCount: number; snapshot: ResourceSnapshot<T> }>());

  const getSyntheticSnapshot = (): ResourceSnapshot<T> => {
    const resetCount = appStore.resetCount;
    const cached = syntheticRef.current.get(storeKey);
    if (cached && cached.resetCount === resetCount) return cached.snapshot;
    const snapshot: ResourceSnapshot<T> = {
      url: storeKey,
      data: appStore.isSuspended ? null : options.initial ? options.initial() : null,
      status: "idle",
      error: null,
      etag: null,
      updatedAt: null,
      revision: 0,
    };
    syntheticRef.current.set(storeKey, { resetCount, snapshot });
    return snapshot;
  };

  const getSnapshot = useCallback((): PollResult<T> => {
    const snapshot = appStore.has(storeKey) ? appStore.getSnapshot<T>(storeKey) : getSyntheticSnapshot();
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

  const subscribe = useCallback(
    (onChange: () => void) => appStore.subscribe(onChange, storeKey),
    [storeKey],
  );

  useEffect(() => {
    if (!enabled) return undefined;
    pruneExcept(projectionRef.current, storeKey);
    pruneExcept(syntheticRef.current, storeKey);
    const holder = { load };
    activeHolderRef.current = { storeKey, specKey, holder };
    appStore.register<T>({
      key: storeKey,
      load: (signal: AbortSignal) => holder.load(signal),
      topics: liveTopics,
      intervalMs,
      liveIntervalMs: sseIntervalMs,
      initial: () => {
        const cached = syntheticRef.current.get(storeKey);
        if (cached && !appStore.isSuspended && cached.resetCount === appStore.resetCount) {
          return cached.snapshot.data as T | null;
        }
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
    if (active && active.storeKey === storeKey) active.holder.load = load;
  }, [storeKey, load]);

  useEffect(() => {
    const active = activeHolderRef.current;
    if (!active || active.storeKey !== storeKey || active.specKey === specKey) return;
    active.specKey = specKey;
    appStore.register<T>({
      key: storeKey,
      load: (signal: AbortSignal) => active.holder.load(signal),
      topics: liveTopics,
      intervalMs,
      liveIntervalMs: sseIntervalMs,
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [storeKey, intervalMs, sseIntervalMs, liveTopicsKey, enabled]);

  return useSyncExternalStore(subscribe, getSnapshot, getSnapshot);
}

export function useStoreResetCount(): number {
  return useSyncExternalStore(subscribeAppStoreReset, () => appStore.resetCount, () => appStore.resetCount);
}
