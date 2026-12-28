import { useCallback, useEffect, useRef, useState, type RefObject } from "react";

import { subscribeAuthEpoch, subscribeAuthSync } from "../api.ts";
import { pageHidden } from "../validated.ts";
import { useStableCallback } from "./useStableCallback.ts";

/** Ref that always holds the latest render value. */
export function useLatestRef<T>(value: T): RefObject<T> {
  const ref = useRef(value);
  ref.current = value;
  return ref;
}

/** Visibility-aware polling loop with AbortController & single-flight guard. */
export function useVisiblePoll(
  enabled: boolean,
  intervalMs: number,
  run: (signal: AbortSignal) => Promise<void>,
  deps: readonly unknown[],
): void {
  const runRef = useLatestRef(run);
  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    let inFlight = false;
    let controller: AbortController | null = null;
    const tick = async () => {
      if (pageHidden(document) || inFlight) return;
      inFlight = true;
      controller = new AbortController();
      try {
        await runRef.current(controller.signal);
      } catch (cause) {
        if (cause instanceof DOMException && cause.name === "AbortError") return;
      } finally {
        if (!cancelled) inFlight = false;
      }
    };
    const onVisibility = () => {
      if (!pageHidden(document)) void tick();
    };
    void tick();
    const timer = window.setInterval(() => void tick(), intervalMs);
    document.addEventListener("visibilitychange", onVisibility);
    return () => {
      cancelled = true;
      controller?.abort();
      window.clearInterval(timer);
      document.removeEventListener("visibilitychange", onVisibility);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [enabled, intervalMs, ...deps]);
}

/**
 * Measure an element's clientWidth with ResizeObserver + window resize fallback.
 * `rebindKey` re-attaches when a late-mounted ref node appears without remount
 * (e.g. navigating from an invalid route to a valid one).
 */
export function useElementWidth(
  ref: RefObject<HTMLElement | null>,
  padding = 0,
  onMeasure?: () => void,
  rebindKey?: unknown,
): number {
  const [width, setWidth] = useState(0);
  const after = useStableCallback(onMeasure ?? (() => undefined));
  useEffect(() => {
    const node = ref.current;
    if (!node) return;
    const measure = () => {
      const next = Math.max(0, Math.floor(node.clientWidth - padding));
      setWidth(next);
      after();
    };
    measure();
    if (typeof ResizeObserver === "function") {
      const observer = new ResizeObserver(measure);
      observer.observe(node);
      return () => observer.disconnect();
    }
    window.addEventListener("resize", measure);
    return () => window.removeEventListener("resize", measure);
  }, [ref, padding, after, rebindKey]);
  return width;
}

/** Tracks whether the component is currently mounted. */
export function useMountedRef(): RefObject<boolean> {
  const mounted = useRef(true);
  useEffect(() => {
    mounted.current = true;
    return () => {
      mounted.current = false;
    };
  }, []);
  return mounted;
}

/** Toggleable ReadonlySet state with stable toggle helper. */
export function useToggleSet(
  initial?: Iterable<string>,
): [ReadonlySet<string>, (id: string) => void] {
  const [set, setSet] = useState<ReadonlySet<string>>(() => new Set(initial));
  const toggle = useCallback((id: string) => {
    setSet((cur) => {
      const next = new Set(cur);
      if (!next.delete(id)) next.add(id);
      return next;
    });
  }, []);
  return [set, toggle];
}

/** Subscribe to both auth epoch and cross-tab auth sync invalidations. */
export function useAuthReset(onReset: () => void): void {
  const stable = useStableCallback(onReset);
  useEffect(() => {
    const u1 = subscribeAuthEpoch(stable);
    const u2 = subscribeAuthSync(stable);
    return () => {
      u1();
      u2();
    };
  }, [stable]);
}

function keepOrder<T>(items: readonly T[], key: (item: T) => string, locked: readonly string[]): T[] {
  const rank = new Map(locked.map((k, index) => [k, index]));
  const known = items.filter((item) => rank.has(key(item)));
  known.sort((a, b) => (rank.get(key(a)) ?? 0) - (rank.get(key(b)) ?? 0));
  return [...known, ...items.filter((item) => !rank.has(key(item)))];
}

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

const KEY_OWNER_SELECTOR =
  'input, textarea, select, [contenteditable]:not([contenteditable="false"]), .xterm, [role="dialog"], [data-side-chat], [data-command-palette]';

export const keyOwnedBy = (element: Element | null): boolean =>
  typeof element?.closest === "function" && element.closest(KEY_OWNER_SELECTOR) !== null;

type DelayedState<A> =
  | { readonly phase: "idle"; readonly key: string }
  | { readonly phase: "pending"; readonly key: string; readonly showAt: number }
  | { readonly phase: "shown"; readonly key: string; readonly value: A; readonly holdUntil: number };

export function useDelayedStatus<A>(
  key: string,
  value: A | null,
  options?: { readonly showDelayMs?: number; readonly minVisibleMs?: number },
): A | null {
  const [state, setState] = useState<DelayedState<A> | null>(null);
  const [firedAt, setFiredAt] = useState<number | null>(null);
  const showDelay = options?.showDelayMs ?? 400;
  const minVisible = options?.minVisibleMs ?? 400;
  const deadline = state?.phase === "pending" ? state.showAt : state?.phase === "shown" ? state.holdUntil : null;
  const now = Date.now();
  const reached = (at: number) => (deadline !== null && firedAt === deadline) || now >= at;
  let next: DelayedState<A>;
  if (state === null || state.key !== key) {
    next = value === null ? { phase: "idle", key } : { phase: "pending", key, showAt: now + showDelay };
  } else if (state.phase === "idle") {
    next = value === null ? state : { phase: "pending", key, showAt: now + showDelay };
  } else if (state.phase === "pending") {
    next =
      value === null
        ? { phase: "idle", key }
        : reached(state.showAt)
          ? { phase: "shown", key, value, holdUntil: now + minVisible }
          : state;
  } else {
    next =
      value === null
        ? reached(state.holdUntil)
          ? { phase: "idle", key }
          : state
        : Object.is(value, state.value)
          ? state
          : { ...state, value };
  }
  if (next !== state) setState(next);
  const nextDeadline = next.phase === "pending" ? next.showAt : next.phase === "shown" ? next.holdUntil : null;
  useEffect(() => {
    if (nextDeadline === null) return;
    const timer = window.setTimeout(() => setFiredAt(nextDeadline), Math.max(0, nextDeadline - Date.now()));
    return () => window.clearTimeout(timer);
  }, [nextDeadline]);
  return next.phase === "shown" && next.key === key ? next.value : null;
}
