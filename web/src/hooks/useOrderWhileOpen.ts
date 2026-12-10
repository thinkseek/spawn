// Rows that hold still under the pointer: while a list is open, the order of
// the rows already shown is locked, and rows that arrive later (a live poll)
// append at the end instead of reshuffling what the cursor is on.
import { useRef } from "react";

/** `items` in the `locked` key order; keys not in `locked` follow, in their
 * own order. Keys that left `items` simply drop out. */
export function keepOrder<T>(items: readonly T[], key: (item: T) => string, locked: readonly string[]): T[] {
  const rank = new Map(locked.map((k, index) => [k, index]));
  const known = items.filter((item) => rank.has(key(item)));
  known.sort((a, b) => (rank.get(key(a)) ?? 0) - (rank.get(key(b)) ?? 0));
  return [...known, ...items.filter((item) => !rank.has(key(item)))];
}

/** `items`, with the order frozen from the first render while `open`.
 * Closing, or a new `epoch` (say, a new search query), takes a fresh order. */
export function useOrderWhileOpen<T>(
  items: readonly T[],
  key: (item: T) => string,
  open: boolean,
  epoch: unknown = null,
): readonly T[] {
  const lock = useRef<{ epoch: unknown; keys: readonly string[] } | null>(null);
  if (!open) {
    lock.current = null;
    return items;
  }
  const locked = lock.current !== null && Object.is(lock.current.epoch, epoch) ? lock.current.keys : null;
  const ordered = locked === null ? [...items] : keepOrder(items, key, locked);
  lock.current = { epoch, keys: ordered.map(key) };
  return ordered;
}
