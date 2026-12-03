// Focus retention for the virtualized tree views (issue #389, R2 P1-3).
//
// A row's label is a real `<button>` with `tabIndex={-1}`: a mouse click
// focuses it even though it is not in the Tab order. When arrow navigation
// then moves the selection past the virtual window, the clicked row unmounts
// and the browser resets `document.activeElement` to `<body>`. Key events
// after that target `body` and no longer bubble through the persistent tree
// container, so ArrowUp/ArrowDown navigation stops dead.
//
// Before moving the selection, each tree's keydown handler calls
// [`retainTreeFocus`]: if focus currently sits on a descendant of the
// persistent (non-windowed) tree container, focus is moved to the container
// itself with `preventScroll`, so the container — which carries
// `role="tree"` and `tabIndex={0}` and outlives every windowed row — keeps
// the key stream alive. The decision is a pure function over structural node
// shapes so it is unit-tested under `node --test` without a DOM; the views
// pass `event.currentTarget` and `document.activeElement`.

/** The structural node shape the retention decision reads. `HTMLElement`
 * satisfies it (method signatures are checked bivariantly); test doubles
 * implement just `contains` and `focus`. */
export interface TreeFocusNode {
  contains(other: unknown): boolean;
  focus(options?: { preventScroll?: boolean }): void;
}

/** The row-navigation keys the virtual trees handle (the family named in
 * the R2 fix; each view wires the subset it actually implements). */
export const TREE_NAV_KEYS: readonly string[] = [
  "ArrowUp",
  "ArrowDown",
  "Home",
  "End",
  "PageUp",
  "PageDown",
];

/** Whether `key` is one of the tree row-navigation keys. */
export function isTreeNavKey(key: string): boolean {
  return TREE_NAV_KEYS.includes(key);
}

/**
 * Keep keyboard navigation anchored on the persistent tree container.
 *
 * When `activeElement` is a descendant of `container` (typically the
 * clicked row button that is about to unmount), focus the container with
 * `{ preventScroll: true }` and return `true`. When focus is already on the
 * container, on an outside element (e.g. `body` after a lost focus), or when
 * either argument is missing, do nothing and return `false`.
 */
export function retainTreeFocus(
  container: TreeFocusNode | null | undefined,
  activeElement: unknown,
): boolean {
  if (!container || activeElement === null || activeElement === undefined) return false;
  if (activeElement === container) return false;
  if (!container.contains(activeElement)) return false;
  container.focus({ preventScroll: true });
  return true;
}
