import {
  Fragment,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type HTMLAttributes,
  type ReactNode,
  type Ref,
  type UIEvent,
} from "react";

import { DEFAULT_OVERSCAN, computeVirtualRange, type VirtualLayout, type VirtualRange } from "./virtualList.ts";

function cx(...parts: Array<string | false | null | undefined>): string {
  return parts.filter(Boolean).join(" ");
}

function mergeRefs<T>(...refs: Array<Ref<T> | undefined>) {
  return (node: T | null): void => {
    for (const ref of refs) {
      if (typeof ref === "function") ref(node);
      else if (ref) (ref as { current: T | null }).current = node;
    }
  };
}

export interface VirtualViewportProps {
  layout: VirtualLayout;
  overscan?: number;
  scrollRef?: Ref<HTMLDivElement>;
  contentRef?: Ref<HTMLDivElement>;
  scrollClassName?: string;
  contentClassName?: string;
  contentStyle?: CSSProperties;
  onScroll?: (event: UIEvent<HTMLDivElement>) => void;
  contentProps?: HTMLAttributes<HTMLDivElement>;
  renderRow: (index: number, range: VirtualRange) => ReactNode;
  renderOverlay?: (range: VirtualRange) => ReactNode;
  renderTop?: (range: VirtualRange) => ReactNode;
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

  useLayoutEffect(() => {
    const element = internalScrollRef.current;
    if (!element) return;
    setViewportHeight(element.clientHeight);
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(() => setViewportHeight(element.clientHeight));
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const element = internalScrollRef.current;
    if (element && element.scrollTop !== scrollTop) setScrollTop(element.scrollTop);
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

  const indices = useMemo(
    () => Array.from({ length: Math.max(0, range.end - range.start) }, (_, i) => range.start + i),
    [range.start, range.end],
  );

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
