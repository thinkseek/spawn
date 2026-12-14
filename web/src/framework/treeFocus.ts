export interface TreeFocusNode {
  contains(other: unknown): boolean;
  focus(options?: { preventScroll?: boolean }): void;
}

export const TREE_NAV_KEYS: readonly string[] = [
  "ArrowUp",
  "ArrowDown",
  "Home",
  "End",
  "PageUp",
  "PageDown",
];

export function isTreeNavKey(key: string): boolean {
  return TREE_NAV_KEYS.includes(key);
}

export function retainTreeFocus(
  container: TreeFocusNode | null | undefined,
  activeElement: unknown,
): boolean {
  if (!container || activeElement == null || activeElement === container) return false;
  if (!container.contains(activeElement)) return false;
  container.focus({ preventScroll: true });
  return true;
}
