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
   * scroll node to preserve the pending anchor. The anchor is consumed only
   * when a target is applied OR the anchored key vanished (no target). A
   * restore whose target already equals the current scroll position (a
   * zero-adjustment consecutive commit, e.g. a layout measurement that
   * lands on the same offset) leaves the pending anchor in place so the
   * NEXT consecutive commit can still restore it; this closes the
   * Wave 6 / issue #484 item 2 race where the first no-op commit consumed
   * the anchor and the following real layout shift jumped the scroll.
   * Returns true when a pending anchor was resolved against this layout
   * (whether or not the scroll top moved); false when nothing was pending
   * or the anchored key disappeared (the caller may then apply its own
   * fallback, e.g. stick-to-bottom). */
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
      // Compute the target BEFORE consuming the anchor: a zero-adjustment
      // restore must retain the pending anchor for the next consecutive
      // commit (issue #484 item 2).
      const target = scrollTopForKeyAnchor(keys, layout, pending.anchor, element.clientHeight);
      if (target === null) {
        // The anchored key is gone from this keys/layout: the anchor can
        // never resolve again.
        pendingRef.current = null;
        return false;
      }
      if (Math.abs(element.scrollTop - target) <= 0.5) {
        // Already at the target (a no-op commit). Keep the anchor pending
        // so a following commit with a changed layout/measurement restores
        // it; a later scroll capture replaces it.
        return true;
      }
      element.scrollTop = target;
      pendingRef.current = null;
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
