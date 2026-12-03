// Thin React binding for [`ResourceStore`](./store.ts) (issue #389). The
// store itself is framework-agnostic and Node-testable; this module is the
// only React surface: one `useSyncExternalStore` hook that also claims the
// resource for the mounted component's lifetime.

import { useEffect, useSyncExternalStore } from "react";

import type { ResourceSnapshot, ResourceStore } from "./store.ts";

/** Subscribe to one registered resource's snapshot. The hook retains the
 * URL while mounted (starting its read/poll loop on first claim) and
 * releases it on unmount. Re-renders happen only when the cached snapshot
 * identity changes, which the store guarantees is only on effective state
 * changes (a 304 returning the same normalized object does not bump).
 *
 * The same getter is supplied as the server snapshot: registration happens
 * during render before this hook runs, and the store's cached (or
 * deterministic idle) snapshot is safe to read under `renderToStaticMarkup`;
 * effects (and therefore the retain claim / fetch) never run there. */
export function useResource<T, TSignal = unknown, TTopic extends string = string>(
  store: ResourceStore<TSignal, TTopic>,
  url: string,
): ResourceSnapshot<T> {
  useEffect(() => store.retain(url), [store, url]);
  const getSnapshot = () => store.getSnapshot<T>(url);
  return useSyncExternalStore((onChange) => store.subscribe(onChange), getSnapshot, getSnapshot);
}

/** The effective data of a resource (`snapshot.data`), for components that
 * render only the model. */
export function useResourceData<T, TSignal = unknown, TTopic extends string = string>(
  store: ResourceStore<TSignal, TTopic>,
  url: string,
): T | null {
  return useResource<T, TSignal, TTopic>(store, url).data;
}
