// React wiring for the stable-key scroll anchors in virtualList.ts
// (#472): views with prepended rows, expandable rows or measured-height
// changes capture the keyed row at the scroll top on every scroll and,
// after a keys/layout commit, restore the scroll top that keeps that same
// key at the same intra-row offset. The pure math and its expansion
// cases are pinned in test/virtualList.test.ts; this hook is the thin
// stateful boundary used by MissionTimeline, TraceView and
// SessionStreamView.

import { useCallback, useMemo, useRef } from "react";
import type { UIEvent } from "react";

import { captureKeyAnchor, scrollTopForKeyAnchor } from "./virtualList.ts";
import type { KeyAnchor, VirtualLayout } from "./virtualList.ts";

interface PendingAnchor<K> {
  readonly keys: readonly K[];
  readonly layout: VirtualLayout;
  readonly anchor: KeyAnchor<K>;
}

export interface KeyScrollAnchorApi<K> {
  /** Capture the keyed row at `element.scrollTop` against the current
   * keys/layout. Call from the view's scroll handler and after a
   * programmatic scroll (reveal/scrollIntoView) so the next restore does
   * not fight it. */
  capture: (
    element: HTMLDivElement | null,
    keys: readonly K[],
    layout: VirtualLayout,
  ) => void;
  /** VirtualViewport `onScroll` adapter. */
  handleScroll: (
    event: UIEvent<HTMLDivElement>,
    keys: readonly K[],
    layout: VirtualLayout,
  ) => void;
  /** After a keys/layout commit (in a `useLayoutEffect`), reposition the
   * scroll node to preserve the pending anchor. The anchor is one-shot:
   * it is consumed whether or not the key survived. Returns true when a
   * scroll position was applied; false when nothing was pending or the
   * anchored key disappeared (the caller may then apply its own fallback,
   * e.g. stick-to-bottom). */
  restore: (
    element: HTMLDivElement | null,
    keys: readonly K[],
    layout: VirtualLayout,
  ) => boolean;
  /** Drop a pending anchor (a stick-to-bottom takeover or a filter reset). */
  clear: () => void;
}

export function useKeyScrollAnchor<K>(): KeyScrollAnchorApi<K> {
  const pendingRef = useRef<PendingAnchor<K> | null>(null);

  const capture = useCallback(
    (element: HTMLDivElement | null, keys: readonly K[], layout: VirtualLayout) => {
      if (!element || keys.length === 0) return;
      const anchor = captureKeyAnchor(keys, layout, element.scrollTop);
      if (anchor) pendingRef.current = { keys, layout, anchor };
    },
    [],
  );

  const handleScroll = useCallback(
    (event: UIEvent<HTMLDivElement>, keys: readonly K[], layout: VirtualLayout) => {
      capture(event.currentTarget, keys, layout);
    },
    [capture],
  );

  const restore = useCallback(
    (element: HTMLDivElement | null, keys: readonly K[], layout: VirtualLayout): boolean => {
      const pending = pendingRef.current;
      if (!pending || !element) return false;
      // One-shot: a later scroll event captures a fresh anchor.
      pendingRef.current = null;
      const target = scrollTopForKeyAnchor(keys, layout, pending.anchor, element.clientHeight);
      if (target === null) return false;
      if (Math.abs(element.scrollTop - target) > 0.5) {
        element.scrollTop = target;
      }
      return true;
    },
    [],
  );

  const clear = useCallback(() => {
    pendingRef.current = null;
  }, []);

  // Stable identity: view restore effects keyed on this API must not re-run
  // (and consume the one-shot pending anchor) on every unrelated render.
  return useMemo<KeyScrollAnchorApi<K>>(
    () => ({ capture, handleScroll, restore, clear }),
    [capture, handleScroll, restore, clear],
  );
}
