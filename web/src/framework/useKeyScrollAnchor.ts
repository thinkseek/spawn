import { useCallback, useMemo, useRef, type UIEvent } from "react";

import { captureKeyAnchor, scrollTopForKeyAnchor, type KeyAnchor, type VirtualLayout } from "./virtualList.ts";

interface PendingAnchor<K> {
  readonly keys: readonly K[];
  readonly layout: VirtualLayout;
  readonly anchor: KeyAnchor<K>;
}

export interface KeyScrollAnchorApi<K> {
  capture: (element: HTMLDivElement | null, keys: readonly K[], layout: VirtualLayout) => void;
  handleScroll: (event: UIEvent<HTMLDivElement>, keys: readonly K[], layout: VirtualLayout) => void;
  restore: (element: HTMLDivElement | null, keys: readonly K[], layout: VirtualLayout) => boolean;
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
      const target = scrollTopForKeyAnchor(keys, layout, pending.anchor, element.clientHeight);
      if (target === null) {
        pendingRef.current = null;
        return false;
      }
      if (Math.abs(element.scrollTop - target) <= 0.5) return true;
      element.scrollTop = target;
      pendingRef.current = null;
      return true;
    },
    [],
  );

  const clear = useCallback(() => {
    pendingRef.current = null;
  }, []);

  return useMemo<KeyScrollAnchorApi<K>>(
    () => ({ capture, handleScroll, restore, clear }),
    [capture, handleScroll, restore, clear],
  );
}
