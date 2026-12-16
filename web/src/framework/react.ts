import { useEffect, useSyncExternalStore } from "react";

import type { ResourceSnapshot, ResourceStore } from "./store.ts";

export function useResource<T, TSignal = unknown, TTopic extends string = string>(
  store: ResourceStore<TSignal, TTopic>,
  url: string,
): ResourceSnapshot<T> {
  useEffect(() => store.retain(url), [store, url]);
  const getSnapshot = () => store.getSnapshot<T>(url);
  return useSyncExternalStore((onChange) => store.subscribe(onChange, url), getSnapshot, getSnapshot);
}
