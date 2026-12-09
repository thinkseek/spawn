// A live list's misclick guard: a row that moved (or arrived) with no input of
// the owner's just before swallows a press within MOVED_ROW_PRESS_DELAY_MS,
// with its click, so a poll's reorder never turns into the wrong row's click.
import { useEffect, useLayoutEffect, useRef, type RefObject } from "react";

export const MOVED_ROW_PRESS_DELAY_MS = 500;
export const OWN_INPUT_WINDOW_MS = 500;

const FOLLOW_UPS = ["click", "auxclick", "dblclick", "contextmenu"] as const;

/** `measure` reads the rows' `offsetTop`s; call it after every layout. */
export type ShiftGuard = { measure(): void; dispose(): void };

export function createShiftGuard(list: HTMLElement, clock: () => number = Date.now): ShiftGuard {
  const doc = list.ownerDocument;
  const tops = new WeakMap<Element, number>();
  const movedAt = new WeakMap<Element, number>();
  const blocked = new Set<number>();
  let lastOwnInputAt = Number.NEGATIVE_INFINITY;
  let measured = false;

  const swallow = (e: Event) => {
    e.preventDefault();
    e.stopImmediatePropagation();
  };
  // Typing into a field is not the owner's move; Enter, a shortcut or j/k is.
  const onKey = (e: KeyboardEvent) => {
    const el = e.target as HTMLElement | null;
    const typing = Boolean(el && (el.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(el.tagName ?? "")));
    if (e.key === "Enter" || e.ctrlKey || e.metaKey || e.altKey || !typing) lastOwnInputAt = clock();
  };
  const onPointerDown = (e: PointerEvent) => {
    let row = e.target as Element | null;
    while (row && row.parentElement !== list) row = row.parentElement;
    const at = row ? movedAt.get(row) : undefined;
    if (at !== undefined && clock() - at < MOVED_ROW_PRESS_DELAY_MS) {
      blocked.add(e.pointerId);
      return swallow(e);
    }
    blocked.clear();
    lastOwnInputAt = clock();
  };
  // A touch's click comes a task after pointerup: release on that click, or
  // soon after a press that never clicks (a scroll's pointercancel).
  const onPointerEnd = (e: PointerEvent) => {
    if (blocked.has(e.pointerId)) setTimeout(() => blocked.delete(e.pointerId), MOVED_ROW_PRESS_DELAY_MS);
  };
  const onFollowUp = (e: Event) => {
    if (blocked.size === 0 || !list.contains(e.target as Node | null)) return;
    swallow(e);
    if (e.type === "click") blocked.clear();
  };
  const listeners: Array<[string, (e: never) => void]> = [
    ["keydown", onKey],
    ["pointerdown", onPointerDown],
    ["pointerup", onPointerEnd],
    ["pointercancel", onPointerEnd],
    ...FOLLOW_UPS.map((type) => [type, onFollowUp] as [string, (e: never) => void]),
  ];
  for (const [type, fn] of listeners) doc.addEventListener(type, fn as EventListener, true);

  return {
    measure() {
      const now = clock();
      const unprompted = now - lastOwnInputAt > OWN_INPUT_WINDOW_MS;
      for (const row of Array.from(list.children ?? [])) {
        const top = (row as HTMLElement).offsetTop;
        const before = tops.get(row);
        const moved = before === undefined ? measured : Math.abs(top - before) > 1;
        if (moved && unprompted) movedAt.set(row, now);
        tops.set(row, top);
      }
      measured = true;
    },
    dispose() {
      for (const [type, fn] of listeners) doc.removeEventListener(type, fn as EventListener, true);
    },
  };
}

/** Guard the list `listRef` points at; `commitKey` changes whenever its
 * rows may have moved (their keys in order, say). */
export function useShiftGuard(listRef: RefObject<HTMLElement | null>, commitKey: string): void {
  const held = useRef<{ list: HTMLElement; guard: ShiftGuard } | null>(null);
  useLayoutEffect(() => {
    const list = listRef.current;
    if (held.current?.list !== list) {
      held.current?.guard.dispose();
      held.current = list ? { list, guard: createShiftGuard(list) } : null;
    }
    held.current?.guard.measure();
  }, [listRef, commitKey]);
  useEffect(
    () => () => {
      held.current?.guard.dispose();
      held.current = null;
    },
    [],
  );
}
