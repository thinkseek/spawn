import { useEffect, useRef, type KeyboardEvent, type PointerEvent } from "react";

import { useLatestRef } from "../../hooks/useCommon";
import { clampDomain, panDomain, zoomDomain, type Domain } from "../../timeWindow";
import { FOCUS_RING, cx, useLocale } from "../ui";

const HEIGHT = 40;
const PAD_Y = 5;
const edgePx = () =>
  typeof window !== "undefined" && window.matchMedia?.("(pointer: coarse)").matches ? 18 : 6;

type Grab =
  | { mode: "move"; x: number; y: number; domain: Domain }
  | { mode: "from" | "to"; domain: Domain }
  | { mode: "select"; x: number; y: number; moved: boolean };

export interface OverviewLine {
  id: string;
  from: number;
  to: number;
  y: number;
  color: string;
}

export function Overview(p: {
  lines: OverviewLine[];
  extent: Domain;
  domain: Domain;
  width: number;
  onDomain: (domain: Domain) => void;
  onGlide: (domain: Domain) => void;
}) {
  const { lines, extent, domain, width, onDomain, onGlide } = p;
  const { t } = useLocale();
  const ref = useRef<HTMLDivElement>(null);
  const grab = useRef<Grab | null>(null);
  const msPerPx = (extent.to - extent.from) / Math.max(width, 1);
  const px = (time: number) => (time - extent.from) / msPerPx;
  const timeAt = (clientX: number) => extent.from + (clientX - (ref.current?.getBoundingClientRect().left ?? 0)) * msPerPx;

  const latest = useLatestRef({ domain, extent, msPerPx, onDomain });
  useEffect(() => {
    const element = ref.current;
    if (!element) return;
    const onWheel = (event: WheelEvent) => {
      event.preventDefault();
      const { domain: cur, extent: full, msPerPx: scale, onDomain: set } = latest.current;
      const anchor = full.from + (event.clientX - element.getBoundingClientRect().left) * scale;
      const step = event.deltaMode === 1 ? 16 : 1;
      if (Math.abs(event.deltaX) > Math.abs(event.deltaY)) {
        set(panDomain(cur, event.deltaX * step * scale, full));
      } else {
        set(zoomDomain(cur, Math.exp(event.deltaY * step * (event.ctrlKey ? 0.01 : 0.002)), anchor, full));
      }
    };
    element.addEventListener("wheel", onWheel, { passive: false });
    return () => element.removeEventListener("wheel", onWheel);
  }, [latest]);

  if (width <= 0) return <div className="flex-1" style={{ height: HEIGHT }} />;

  const x0 = Math.max(0, px(domain.from));
  const x1 = Math.min(width, px(domain.to));
  const whole = x1 - x0 >= width - 1;

  const onPointerDown = (event: PointerEvent<HTMLDivElement>) => {
    if (event.button !== 0) return;
    const x = event.clientX - ref.current!.getBoundingClientRect().left;
    const edge = edgePx();
    if (!whole && Math.abs(x - x0) <= edge) grab.current = { mode: "from", domain };
    else if (!whole && Math.abs(x - x1) <= edge) grab.current = { mode: "to", domain };
    else if (!whole && x > x0 && x < x1) grab.current = { mode: "move", x: event.clientX, y: event.clientY, domain };
    else grab.current = { mode: "select", x: event.clientX, y: event.clientY, moved: false };
    event.currentTarget.setPointerCapture(event.pointerId);
  };
  const onPointerMove = (event: PointerEvent<HTMLDivElement>) => {
    const active = grab.current;
    if (!active) return;
    if (active.mode === "move") {
      if (Math.abs(event.clientY - active.y) > Math.abs(event.clientX - active.x) + 8) {
        grab.current = null;
        return;
      }
      onDomain(panDomain(active.domain, (event.clientX - active.x) * msPerPx, extent));
    } else if (active.mode === "from") {
      onDomain(clampDomain({ from: Math.min(timeAt(event.clientX), active.domain.to - 1), to: active.domain.to }, extent));
    } else if (active.mode === "to") {
      onDomain(clampDomain({ from: active.domain.from, to: Math.max(timeAt(event.clientX), active.domain.from + 1) }, extent));
    } else if (active.mode === "select") {
      if (!active.moved) {
        const dx = Math.abs(event.clientX - active.x);
        const dy = Math.abs(event.clientY - active.y);
        if (dy > dx && dy >= 3) {
          grab.current = null;
          return;
        }
        if (dx < 3) return;
      }
      active.moved = true;
      const a = timeAt(active.x);
      const b = timeAt(event.clientX);
      onDomain(clampDomain({ from: Math.min(a, b), to: Math.max(a, b) }, extent));
    }
  };
  const onPointerUp = (event: PointerEvent<HTMLDivElement>) => {
    const active = grab.current;
    grab.current = null;
    if (active?.mode === "select" && !active.moved) {
      const half = (domain.to - domain.from) / 2;
      const at = timeAt(event.clientX);
      onGlide(clampDomain({ from: at - half, to: at + half }, extent));
    }
  };

  const onKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const step = (domain.to - domain.from) * 0.2;
    if (event.key === "ArrowLeft") {
      event.preventDefault();
      onGlide(panDomain(domain, -step, extent));
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      onGlide(panDomain(domain, step, extent));
    }
  };

  return (
    <div
      ref={ref}
      role="slider"
      tabIndex={0}
      aria-label={t("可见时间窗口", "Visible time window")}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={Math.round((x0 / Math.max(width, 1)) * 100)}
      onKeyDown={onKeyDown}
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerCancel={() => (grab.current = null)}
      className={cx("relative shrink-0 cursor-crosshair touch-none select-none rounded-md bg-muted/60", FOCUS_RING)}
      style={{ width, height: HEIGHT }}
    >
      <svg width={width} height={HEIGHT} className="absolute inset-0" aria-hidden="true">
        <g strokeLinecap="round" strokeWidth={2}>
          {lines.map((line) => {
            const y = PAD_Y + line.y * (HEIGHT - PAD_Y * 2);
            const a = px(line.from);
            return (
              <line
                key={line.id}
                x1={a}
                x2={Math.max(px(line.to), a + 1)}
                y1={y}
                y2={y}
                stroke={line.color}
                opacity={0.75}
              />
            );
          })}
        </g>
        {!whole && (
          <>
            <rect x={0} y={0} width={x0} height={HEIGHT} fill="var(--page-canvas)" opacity={0.6} />
            <rect x={x1} y={0} width={Math.max(0, width - x1)} height={HEIGHT} fill="var(--page-canvas)" opacity={0.6} />
            <rect
              x={x0 + 0.5}
              y={0.5}
              width={Math.max(x1 - x0 - 1, 1)}
              height={HEIGHT - 1}
              rx={5}
              fill="none"
              stroke="var(--muted-foreground)"
              strokeOpacity={0.55}
            />
            {[x0, x1].map((x, index) => (
              <line
                key={index}
                x1={x}
                x2={x}
                y1={HEIGHT / 2 - 7}
                y2={HEIGHT / 2 + 7}
                stroke="var(--foreground)"
                strokeWidth={2}
                strokeLinecap="round"
                className="cursor-ew-resize"
              />
            ))}
          </>
        )}
      </svg>
    </div>
  );
}
