import { animate } from "motion/react";
import type { AnimationPlaybackControls } from "motion/react";
import {
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
  type PointerEvent,
  type RefObject,
} from "react";

import { useElementWidth } from "../../hooks/useCommon";
import { sameFoldMap, type TimeFold } from "../../timeFold";
import { clampDomain, panDomain, refollow, zoomDomain } from "../../timeWindow";
import type { Domain, Follow } from "../../timeWindow";

export type { Follow } from "../../timeWindow";
export { useElementWidth as useWidth };

const DRAG_PX = 3;

export interface TimeWindow {
  domain: Domain;
  extent: Domain;
  follow: Follow;
  scale: number;
  px: (time: number) => number;
  setDomain: (domain: Domain) => void;
  glideTo: (domain: Domain) => void;
  zoomBy: (factor: number) => void;
  zoomTo: (from: number, to: number) => void;
  fit: () => void;
  since: (from: number) => void;
  refold: (map: (time: number) => number) => void;
  stop: () => void;
  latest: RefObject<{ domain: Domain; extent: Domain; scale: number }>;
}

export function useTimeWindow(
  extent: Domain,
  plotW: number,
  reduceMotion: boolean,
): TimeWindow {
  const [follow, setFollow] = useState<Follow>({ mode: "fit" });
  const domain = useMemo(() => {
    if (follow.mode === "fit") return extent;
    if (follow.mode === "tail") {
      return clampDomain({ from: extent.to - follow.width, to: extent.to }, extent);
    }
    if (follow.mode === "since") {
      return clampDomain({ from: Math.max(extent.from, follow.from), to: extent.to }, extent);
    }
    return clampDomain(follow.domain, extent);
  }, [follow, extent]);
  const scale = (domain.to - domain.from) / Math.max(plotW, 1);
  const px = useCallback((time: number) => (time - domain.from) / scale, [domain.from, scale]);

  const latest = useRef({ domain, extent, scale });
  latest.current = { domain, extent, scale };

  const setDomain = useCallback((next: Domain) => {
    const full = latest.current.extent;
    const width = next.to - next.from;
    if (width >= (full.to - full.from) * 0.999) setFollow({ mode: "fit" });
    else if (next.to >= full.to - width * 0.01) setFollow({ mode: "tail", width });
    else setFollow({ mode: "fixed", domain: next });
  }, []);

  const glide = useRef<AnimationPlaybackControls | null>(null);
  const glideEnds = useRef<{ from: Domain; target: Domain } | null>(null);
  const stop = useCallback(() => glide.current?.stop(), []);
  const glideTo = useCallback(
    (target: Domain) => {
      glide.current?.stop();
      if (reduceMotion) {
        setDomain(target);
        return;
      }
      const ends = { from: latest.current.domain, target };
      glideEnds.current = ends;
      glide.current = animate(0, 1, {
        duration: 0.32,
        ease: [0.2, 0.8, 0.2, 1],
        onUpdate: (t) => {
          const { from, target: to } = ends;
          setDomain({
            from: from.from + (to.from - from.from) * t,
            to: from.to + (to.to - from.to) * t,
          });
        },
        onComplete: () => {
          if (glideEnds.current === ends) glideEnds.current = null;
        },
      });
    },
    [reduceMotion, setDomain],
  );
  useEffect(() => () => glide.current?.stop(), []);

  const zoomBy = useCallback(
    (factor: number) => {
      const { domain: current, extent: full } = latest.current;
      glideTo(zoomDomain(current, factor, (current.from + current.to) / 2, full));
    },
    [glideTo],
  );
  const zoomTo = useCallback(
    (from: number, to: number) => {
      const pad = Math.max((to - from) * 0.15, 500);
      glideTo(clampDomain({ from: from - pad, to: to + pad }, latest.current.extent));
    },
    [glideTo],
  );
  const fit = useCallback(() => glideTo(latest.current.extent), [glideTo]);
  const since = useCallback((from: number) => {
    glide.current?.stop();
    setFollow({ mode: "since", from });
  }, []);
  const refold = useCallback((map: (time: number) => number) => {
    const ends = glideEnds.current;
    if (ends) {
      const moved = (d: Domain) => ({ from: map(d.from), to: map(d.to) });
      ends.from = moved(ends.from);
      ends.target = moved(ends.target);
    }
    setFollow((current) => refollow(current, map));
  }, []);

  return {
    domain,
    extent,
    follow,
    scale,
    px,
    setDomain,
    glideTo,
    zoomBy,
    zoomTo,
    fit,
    since,
    refold,
    stop,
    latest,
  };
}

export function useWheelZoom(
  ref: RefObject<HTMLElement | null>,
  view: TimeWindow,
  left: number,
) {
  const offset = useRef(left);
  offset.current = left;
  const { latest, setDomain, stop } = view;
  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const onWheel = (event: WheelEvent) => {
      const { domain, extent, scale } = latest.current;
      const x = event.clientX - element.getBoundingClientRect().left - offset.current;
      if (x < 0) return;
      const lines = event.deltaMode === 1 ? 16 : 1;
      const dx = event.deltaX * lines;
      const dy = event.deltaY * lines;
      if (event.ctrlKey || event.metaKey) {
        event.preventDefault();
        stop();
        const factor = Math.exp(dy * (event.ctrlKey ? 0.01 : 0.002));
        setDomain(zoomDomain(domain, factor, domain.from + x * scale, extent));
      } else if (event.shiftKey || Math.abs(dx) > Math.abs(dy)) {
        event.preventDefault();
        stop();
        setDomain(panDomain(domain, (event.shiftKey && dx === 0 ? dy : dx) * scale, extent));
      }
    };
    element.addEventListener("wheel", onWheel, { passive: false });
    return () => element.removeEventListener("wheel", onWheel);
  }, [ref, latest, setDomain, stop]);
}

const isCoarsePointer = () =>
  typeof window !== "undefined" && window.matchMedia?.("(pointer: coarse)").matches === true;

export function useDragPan(view: TimeWindow) {
  const drag = useRef<{ x: number; y: number | null; domain: Domain; moved: boolean } | null>(null);
  const { latest, setDomain, stop } = view;
  return useMemo(
    () => ({
      begin(clientX: number, clientY?: number) {
        stop();
        drag.current = { x: clientX, y: clientY ?? null, domain: latest.current.domain, moved: false };
      },
      move(clientX: number, clientY?: number): boolean {
        const active = drag.current;
        if (!active) return false;
        const dx = clientX - active.x;
        if (!active.moved) {
          if (active.y !== null && clientY !== undefined) {
            const dy = clientY - active.y;
            if (Math.abs(dy) > Math.abs(dx) && Math.abs(dy) >= DRAG_PX) {
              drag.current = null;
              return false;
            }
          }
          if (Math.abs(dx) < DRAG_PX) return false;
        }
        active.moved = true;
        const { extent, scale } = latest.current;
        setDomain(panDomain(active.domain, -dx * scale, extent));
        return true;
      },
      end(): boolean {
        const moved = drag.current?.moved ?? false;
        drag.current = null;
        return moved;
      },
      cancel() {
        drag.current = null;
      },
      get dragging() {
        return drag.current?.moved ?? false;
      },
    }),
    [latest, setDomain, stop],
  );
}

/** Combined time-window + fold sync + wheel zoom + drag pan for Gantt/trace plots. */
export function useTimelineAxis(
  extent: Domain,
  fold: TimeFold,
  scrollRef: RefObject<HTMLElement | null>,
  labelW: number,
  plotW: number,
  reduceMotion: boolean,
) {
  const view = useTimeWindow(extent, plotW, reduceMotion);
  const { px: viewPx, refold } = view;
  const px = useCallback((time: number) => viewPx(fold.fold(time)), [viewPx, fold]);
  useWheelZoom(scrollRef, view, labelW);
  const pan = useDragPan(view);
  const shownFold = useRef(fold);
  useLayoutEffect(() => {
    const old = shownFold.current;
    if (sameFoldMap(old, fold)) return;
    shownFold.current = fold;
    refold((t) => fold.fold(old.unfold(t)));
  }, [fold, refold]);
  return { view, px, pan };
}

export function nearestPoint<T extends { at: number }>(
  items: readonly T[],
  x: number,
  px: (time: number) => number,
  maxDist?: number,
): T | null {
  let best = maxDist ?? (isCoarsePointer() ? 22 : 7);
  let found: T | null = null;
  for (const item of items) {
    const d = Math.abs(px(item.at) - x);
    if (d < best) {
      best = d;
      found = item;
    }
  }
  return found;
}

export function handleAxisZoomKey(key: string, view: TimeWindow): boolean {
  if (key === "+" || key === "=") view.zoomBy(0.5);
  else if (key === "-") view.zoomBy(2);
  else if (key === "0") view.fit();
  else return false;
  return true;
}

export function useNowWhile(live: boolean): number {
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (!live) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 1_000);
    return () => window.clearInterval(timer);
  }, [live]);
  return now;
}

export function toggleSet<T>(cur: ReadonlySet<T>, item: T): Set<T> {
  const next = new Set(cur);
  if (!next.delete(item)) next.add(item);
  return next;
}

export function useAxisPointer<L extends { x: number }>(p: {
  pan: ReturnType<typeof useDragPan>;
  rootRef: RefObject<HTMLElement | null>;
  locate: (e: PointerEvent | MouseEvent) => L;
  onHover: (loc: L | null, rootX: number, rootY: number) => void;
  onClick: (loc: L) => void;
  onDoubleClick: (loc: L) => void;
}) {
  const { pan, rootRef, locate, onHover, onClick, onDoubleClick } = p;
  return {
    onPointerDown: (e: PointerEvent<HTMLDivElement>) => {
      if (e.button !== 0 || locate(e).x < 0) return;
      pan.begin(e.clientX, e.clientY);
      e.currentTarget.setPointerCapture(e.pointerId);
    },
    onPointerMove: (e: PointerEvent<HTMLDivElement>) => {
      if (pan.move(e.clientX, e.clientY)) {
        onHover(null, 0, 0);
        return;
      }
      const rootRect = rootRef.current!.getBoundingClientRect();
      onHover(locate(e), e.clientX - rootRect.left, e.clientY - rootRect.top);
    },
    onPointerUp: (e: PointerEvent<HTMLDivElement>) => {
      if (!pan.end()) onClick(locate(e));
    },
    onPointerCancel: () => pan.cancel(),
    onPointerLeave: () => onHover(null, 0, 0),
    onDoubleClick: (e: MouseEvent<HTMLDivElement>) => onDoubleClick(locate(e)),
  };
}
