// The reusable React wrapper around [`VirtualLayout`](./virtualList.ts)
// (issue #389). It owns the scroll position and viewport size, derives the
// windowed range with O(log N) geometry, and renders only the rows in that
// range inside a full-height relative content element (so absolute row
// coordinates and full-size SVG overlays keep their existing coordinate
// space). Heavy overlay layers can be windowed through `renderOverlay` and
// paint-above rows through `renderTop`.
//
// The component is deliberately headless about styling: the caller supplies
// the exact scroll/content class names and all content attributes and
// handlers, so wiring an existing view changes only *which* row nodes are
// mounted, never its visual contract.

import {
  Fragment,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type {
  CSSProperties,
  HTMLAttributes,
  ReactNode,
  Ref,
  UIEvent,
} from "react";

import { DEFAULT_OVERSCAN, computeVirtualRange } from "./virtualList.ts";
import type { VirtualLayout, VirtualRange } from "./virtualList.ts";

function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

/** Merge an internal ref with a caller-supplied ref (object or callback). */
function mergeRefs<T>(...refs: Array<Ref<T> | undefined>) {
  return (node: T | null): void => {
    for (const ref of refs) {
      if (typeof ref === "function") {
        ref(node);
      } else if (ref) {
        (ref as { current: T | null }).current = node;
      }
    }
  };
}

export interface VirtualViewportProps {
  /** The geometry index (fixed or variable heights). */
  layout: VirtualLayout;
  /** Rows rendered beyond the visible edges (default 8). */
  overscan?: number;
  /** Ref for the scroll element (the view's own scroll logic/zoom hooks). */
  scrollRef?: Ref<HTMLDivElement>;
  /** Ref for the full-height content element (hit-testing rects). */
  contentRef?: Ref<HTMLDivElement>;
  /** Class names for the scroll container (preserve the existing ones). */
  scrollClassName?: string;
  /** Class names for the relative full-height content element. */
  contentClassName?: string;
  /** Extra inline style for the content element (merged after height). */
  contentStyle?: CSSProperties;
  /** Called after the viewport's own scroll bookkeeping. */
  onScroll?: (event: UIEvent<HTMLDivElement>) => void;
  /** Attributes/handlers for the content element: `role`, `aria-label`,
   * `tabIndex`, `onKeyDown`, pointer handlers, … */
  contentProps?: HTMLAttributes<HTMLDivElement>;
  /** Render one windowed row. The returned element MUST carry a stable key
   * (the row's model key) so scrolling reconciles rows by identity. */
  renderRow: (index: number, range: VirtualRange) => ReactNode;
  /** Optional overlay inside the content, after the rows (e.g. the full
   * coordinate-space SVG; window its per-row marks with `range`). */
  renderOverlay?: (range: VirtualRange) => ReactNode;
  /** Optional layer painted above the overlay (e.g. lane headers that must
   * sit over the plot). */
  renderTop?: (range: VirtualRange) => ReactNode;
  /** Content shown directly in the scroll element when the layout has zero
   * rows (e.g. a "no matches" message). The scroll node — and therefore any
   * width/wheel hooks bound to `scrollRef` — stays mounted. */
  emptyContent?: ReactNode;
}

export function VirtualViewport({
  layout,
  overscan = DEFAULT_OVERSCAN,
  scrollRef,
  contentRef,
  scrollClassName,
  contentClassName,
  contentStyle,
  onScroll,
  contentProps,
  renderRow,
  renderOverlay,
  renderTop,
  emptyContent,
}: VirtualViewportProps) {
  const internalScrollRef = useRef<HTMLDivElement | null>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(0);

  // Measure the viewport before the first paint and follow resizes (the
  // flex layout and the label column can change the height).
  useLayoutEffect(() => {
    const element = internalScrollRef.current;
    if (!element) return;
    setViewportHeight(element.clientHeight);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => {
      setViewportHeight(element.clientHeight);
    });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  // The owner may move the scroll position directly (stick-to-bottom jumps,
  // the shared scrollRowIntoView helper). The DOM is the source of truth:
  // after every commit, adopt a programmatic scrollTop so the window never
  // lags the real position. This also makes the initial stick-to-bottom
  // mount correct before first paint: the parent's layout effect jumps the
  // scroll node, and the re-render triggered by the measurement picks it up
  // here and synchronously re-windows.
  useLayoutEffect(() => {
    const element = internalScrollRef.current;
    if (element && element.scrollTop !== scrollTop) {
      setScrollTop(element.scrollTop);
    }
  });

  const range = useMemo(
    () => computeVirtualRange(layout, scrollTop, viewportHeight, overscan),
    [layout, scrollTop, viewportHeight, overscan],
  );

  const handleScroll = (event: UIEvent<HTMLDivElement>) => {
    setScrollTop(event.currentTarget.scrollTop);
    onScroll?.(event);
  };

  const { className: extraContentClassName, style: extraContentStyle, ...restContentProps } =
    contentProps ?? {};

  const indices = useMemo(() => {
    const out: number[] = [];
    for (let index = range.start; index < range.end; index += 1) out.push(index);
    return out;
  }, [range.start, range.end]);

  return (
    <div
      ref={mergeRefs<HTMLDivElement>(internalScrollRef, scrollRef)}
      className={scrollClassName}
      onScroll={handleScroll}
    >
      {layout.count === 0 && emptyContent !== undefined ? (
        emptyContent
      ) : (
        <div
          ref={mergeRefs<HTMLDivElement>(contentRef)}
          className={cx(contentClassName, extraContentClassName)}
          style={{
            height: layout.totalHeight,
            position: "relative",
            ...contentStyle,
            ...extraContentStyle,
          }}
          {...restContentProps}
        >
          {indices.map((index) => (
            <Fragment key={index}>{renderRow(index, range)}</Fragment>
          ))}
          {renderOverlay?.(range)}
          {renderTop?.(range)}
        </div>
      )}
    </div>
  );
}
