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

/** State paired with an always-synchronous ref. */
export function useRefState<T>(
  initial: T | (() => T),
): [T, RefObject<T>, (next: T | ((cur: T) => T)) => void] {
  const [value, setValue] = useState(initial);
  const ref = useRef(value);
  ref.current = value;
  const set = useCallback((next: T | ((cur: T) => T)) => {
    setValue((cur) => {
      const resolved = typeof next === "function" ? (next as (c: T) => T)(cur) : next;
      ref.current = resolved;
      return resolved;
    });
  }, []);
  return [value, ref, set];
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

/** Measure an element's clientWidth with ResizeObserver + window resize fallback. */
export function useElementWidth(
  ref: RefObject<HTMLElement | null>,
  padding = 0,
  onMeasure?: () => void,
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
  }, [ref, padding, after]);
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

/** Match a CSS media query reactively (defaults to desktop viewport >= 768px). */
export function useMediaQuery(query = "(min-width: 768px)", fallback = true): boolean {
  const [matches, setMatches] = useState<boolean>(() =>
    typeof window !== "undefined" && typeof window.matchMedia === "function"
      ? window.matchMedia(query).matches
      : fallback,
  );
  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") return;
    const mql = window.matchMedia(query);
    setMatches(mql.matches);
    const onChange = (e: MediaQueryListEvent) => setMatches(e.matches);
    mql.addEventListener("change", onChange);
    return () => mql.removeEventListener("change", onChange);
  }, [query]);
  return matches;
}

export interface VersionedDraft {
  text: string;
  set(text: string): void;
  version(): number;
  release(version: number): boolean;
}

/** Versioned text draft that only clears if untouched since submit. */
export function useVersionedDraft(initial = ""): VersionedDraft {
  const [text, setText] = useState(initial);
  const versionRef = useRef(0);
  const set = useCallback((next: string) => {
    versionRef.current += 1;
    setText(next);
  }, []);
  const version = useCallback(() => versionRef.current, []);
  const release = useCallback(
    (submitted: number) => {
      if (versionRef.current !== submitted) return false;
      set("");
      return true;
    },
    [set],
  );
  return { text, set, version, release };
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

export function usePasteToFocusComposer(composer: RefObject<HTMLTextAreaElement | null>, enabled: boolean): void {
  useEffect(() => {
    if (!enabled) return;
    let inlineAt = -Infinity;
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.shiftKey && event.key.toLowerCase() === "v") {
        inlineAt = event.timeStamp;
      }
    };
    const onPaste = (event: ClipboardEvent) => {
      const area = composer.current;
      const text = event.clipboardData?.getData("text/plain") ?? "";
      if (!area || area.disabled || event.defaultPrevented || text === "" || event.target === area) return;
      if (keyOwnedBy(document.activeElement) || keyOwnedBy(event.target as Element | null)) return;
      event.preventDefault();
      area.focus();
      area.setSelectionRange(area.value.length, area.value.length);
      if (event.timeStamp - inlineAt > 1000) {
        const clipboardData = new DataTransfer();
        clipboardData.setData("text/plain", text);
        if (!area.dispatchEvent(new ClipboardEvent("paste", { bubbles: true, cancelable: true, clipboardData }))) {
          return;
        }
      }
      document.execCommand("insertText", false, text);
    };
    window.addEventListener("keydown", onKeyDown, true);
    document.addEventListener("paste", onPaste);
    return () => {
      window.removeEventListener("keydown", onKeyDown, true);
      document.removeEventListener("paste", onPaste);
    };
  }, [composer, enabled]);
}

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
