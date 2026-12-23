import { scaleTime } from "d3-scale";
import { timeFormat } from "d3-time-format";
import { Crosshair, Maximize2, Minus, Plus } from "lucide-react";
import { motion } from "motion/react";
import { memo, useMemo, type ReactNode } from "react";

import type { VirtualRange } from "../../framework/virtualList.ts";
import { LINEAR, breakLabel, type TimeFold } from "../../timeFold";
import { tickPattern, type Domain } from "../../timeWindow";
import { BTN_ICON, CloseBtn, FOCUS_RING, cx, useLocale } from "../ui";
import { Overview, type OverviewLine } from "./Overview";
import type { TimeWindow } from "./useTimeWindow";

export const LIVE_TAIL_PX = 28;

export interface Tick {
  x: number;
  label: string;
  key: number;
}

export interface BreakMark {
  x0: number;
  x1: number;
  label: string;
  key: number;
}

export const rangeIndices = (range: VirtualRange): number[] =>
  Array.from({ length: range.end - range.start }, (_, o) => range.start + o);

export function useTicks(domain: Domain, plotW: number, fold: TimeFold = LINEAR): Tick[] {
  return useMemo(() => {
    if (plotW <= 0) return [];
    const k = plotW / Math.max(domain.to - domain.from, 1);
    const x = (real: number) => (fold.fold(real) - domain.from) * k;
    const realFrom = fold.unfold(domain.from);
    const realTo = fold.unfold(domain.to);
    const multiDay = realTo - realFrom > 20 * 3_600_000;
    const stretches =
      fold.blocks.length > 1
        ? fold.blocks.map((block, index) => ({
            from: index === 0 ? -Infinity : block.from,
            to: index === fold.blocks.length - 1 ? Infinity : block.to,
          }))
        : [{ from: -Infinity, to: Infinity }];
    const single = stretches.length === 1;
    const out: Tick[] = [];
    let lastX = -Infinity;
    let previousDay: string | null = null;
    const day = timeFormat("%a");
    for (const stretch of stretches) {
      const a = Math.max(stretch.from, realFrom);
      const b = Math.min(stretch.to, realTo);
      if (!(b > a)) continue;
      const width = x(b) - x(a);
      if (width < 40) continue;
      const time = scaleTime().domain([new Date(a), new Date(b)]).range([x(a), x(b)]);
      const values = time.ticks(
        single ? Math.max(3, Math.floor(width / 110)) : Math.max(1, Math.floor(width / 110)),
      );
      const step = values.length > 1 ? values[1].getTime() - values[0].getTime() : 3_600_000;
      const format = timeFormat(tickPattern(step));
      for (const value of values) {
        const at = time(value);
        if (at - lastX < 64) continue;
        const name = day(value);
        const label =
          multiDay && name !== previousDay ? `${name} ${format(value)}` : format(value);
        previousDay = name;
        out.push({ x: at, label, key: value.getTime() });
        lastX = at;
      }
    }
    return out;
  }, [domain.from, domain.to, plotW, fold]);
}

export function useBreaks(domain: Domain, plotW: number, fold: TimeFold): BreakMark[] {
  const { locale } = useLocale();
  return useMemo(() => {
    if (plotW <= 0) return [];
    const k = plotW / Math.max(domain.to - domain.from, 1);
    return fold.breaks
      .map((item) => ({
        x0: (item.at - domain.from) * k,
        x1: (item.at + Math.min(fold.keep, item.to - item.from) - domain.from) * k,
        label: breakLabel(item, locale),
        key: item.from,
      }))
      .filter((mark) => mark.x1 >= 0 && mark.x0 <= plotW);
  }, [domain.from, domain.to, plotW, fold, locale]);
}

const PlotBackdrop = memo(function PlotBackdrop(p: {
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  height: number;
  plotW: number;
}) {
  return (
    <>
      <g>
        {p.breaks.map((mark) => (
          <g key={mark.key}>
            <rect
              x={mark.x0}
              y={0}
              width={Math.max(mark.x1 - mark.x0, 1)}
              height={p.height}
              fill="var(--muted)"
              opacity={0.55}
            />
            {(mark.x1 - mark.x0 >= 12 ? [mark.x0, mark.x1] : []).map((x, index) => (
              <line
                key={index}
                x1={x}
                x2={x}
                y1={0}
                y2={p.height}
                stroke="var(--faint-foreground)"
                strokeWidth={1}
                strokeDasharray="2 3"
                opacity={0.45}
              />
            ))}
          </g>
        ))}
      </g>
      <g>
        {p.ticks.map((tick) => (
          <line
            key={tick.key}
            x1={tick.x}
            x2={tick.x}
            y1={0}
            y2={p.height}
            stroke="var(--border)"
            strokeWidth={1}
            shapeRendering="crispEdges"
          />
        ))}
      </g>
      {p.nowX !== null && p.nowX >= 0 && p.nowX <= p.plotW && (
        <line
          x1={p.nowX}
          x2={p.nowX}
          y1={0}
          y2={p.height}
          stroke="var(--faint-foreground)"
          strokeWidth={1}
          strokeDasharray="2 4"
          opacity={0.6}
        />
      )}
    </>
  );
});

export function PlotSvg(p: {
  clipId: string;
  plotW: number;
  height: number;
  labelW: number;
  breaks: BreakMark[];
  ticks: Tick[];
  nowX: number | null;
  defs?: ReactNode;
  children: ReactNode;
}) {
  return (
    <svg
      aria-hidden="true"
      width={p.plotW}
      height={p.height}
      className="pointer-events-none absolute top-0 overflow-hidden"
      style={{ left: p.labelW }}
    >
      <defs>
        {p.defs}
        <clipPath id={p.clipId}>
          <rect x={0} y={0} width={p.plotW} height={p.height} />
        </clipPath>
      </defs>
      <g clipPath={`url(#${p.clipId})`}>
        <PlotBackdrop breaks={p.breaks} ticks={p.ticks} nowX={p.nowX} height={p.height} plotW={p.plotW} />
        {p.children}
      </g>
    </svg>
  );
}

export function OverviewStrip(p: {
  labelW: number;
  plotW: number;
  duration: string;
  subtitle: ReactNode;
  lines: OverviewLine[];
  extent: Domain;
  domain: Domain;
  view: TimeWindow;
}) {
  return (
    <div className="flex shrink-0 items-stretch px-4 sm:px-5">
      <div className="flex shrink-0 flex-col justify-center pr-3 text-caption" style={{ width: p.labelW - 16 }}>
        <span className="tnum text-muted-foreground">{p.duration}</span>
        <span className="tnum truncate text-faint-foreground">{p.subtitle}</span>
      </div>
      <Overview
        lines={p.lines}
        extent={p.extent}
        domain={p.domain}
        width={p.plotW}
        onDomain={p.view.setDomain}
        onGlide={p.view.glideTo}
      />
    </div>
  );
}

export function AxisRow(p: {
  ticks: Tick[];
  labelW: number;
  plotW: number;
  caption: string;
  breaks?: BreakMark[];
}) {
  return (
    <div className="relative mt-2 h-7 shrink-0 border-b border-surface-border">
      <span className="absolute inset-y-0 left-4 flex items-center text-micro font-medium uppercase tracking-[0.08em] text-faint-foreground sm:left-5">
        {p.caption}
      </span>
      <div className="absolute inset-y-0 overflow-hidden" style={{ left: p.labelW, width: p.plotW }}>
        {p.ticks.map((tick, index) => (
          <span
            key={tick.key}
            className="tnum absolute top-1/2 whitespace-nowrap text-micro text-muted-foreground"
            style={{
              left: tick.x,
              transform: `translate(${index === 0 && tick.x < 30 ? "0" : tick.x > p.plotW - 28 ? "-100%" : "-50%"}, -50%)`,
            }}
          >
            {tick.label}
          </span>
        ))}
        {(p.breaks ?? []).map((mark) =>
          mark.x1 - mark.x0 >= 18 ? (
            <span
              key={`break-${mark.key}`}
              title={mark.label}
              className="absolute inset-y-1 flex items-center justify-center overflow-hidden rounded-sm bg-muted text-micro whitespace-nowrap text-faint-foreground"
              style={{ left: mark.x0, width: mark.x1 - mark.x0 }}
            >
              {mark.x1 - mark.x0 >= 64 ? mark.label : "⋯"}
            </span>
          ) : null,
        )}
      </div>
    </div>
  );
}

export function TailGradient({ id, color }: { id: string; color: string }) {
  return (
    <linearGradient id={id} x1="0" x2="1">
      <stop offset="0" stopColor={color} stopOpacity="1" />
      <stop offset="1" stopColor={color} stopOpacity="0.15" />
    </linearGradient>
  );
}

export function LiveTail(p: {
  x0: number;
  x1: number;
  cy: number;
  h: number;
  color: string;
  gradient: string;
  stalled?: boolean;
}) {
  const tail = Math.min(Math.max(p.x1 - p.x0, 0), LIVE_TAIL_PX);
  return (
    <>
      <rect x={p.x1 - tail} y={p.cy - p.h / 2} width={tail} height={p.h} fill={`url(#${p.gradient})`} />
      <line
        x1={p.x1}
        x2={p.x1}
        y1={p.cy - p.h / 2 - 3}
        y2={p.cy + p.h / 2 + 3}
        stroke={p.color}
        strokeWidth={2}
        strokeLinecap="round"
        strokeDasharray={p.stalled ? "2 3" : undefined}
        className={p.stalled ? undefined : "animate-live-edge"}
      />
    </>
  );
}

export function IconButton(p: {
  label: string;
  onClick: () => void;
  active?: boolean;
  pressed?: boolean;
  children: ReactNode;
}) {
  return (
    <button
      type="button"
      aria-label={p.label}
      aria-pressed={p.pressed}
      title={p.label}
      onClick={p.onClick}
      className={cx(BTN_ICON, "rounded-md", FOCUS_RING, p.active && "text-foreground")}
    >
      {p.children}
    </button>
  );
}

export function ZoomControls(p: { view: TimeWindow; fitLabel: string; children?: ReactNode }) {
  const { t } = useLocale();
  return (
    <div className="ml-auto flex shrink-0 items-center gap-1">
      <span className="mr-2 hidden text-caption text-faint-foreground 2xl:inline">
        {t("⌘/Ctrl + 滚轮缩放 · 拖动平移", "⌘/Ctrl + scroll to zoom · drag to pan")}
      </span>
      <IconButton label={t("缩小 (−)", "Zoom out (−)")} onClick={() => p.view.zoomBy(2)}>
        <Minus size={13} />
      </IconButton>
      <IconButton label={t("放大 (+)", "Zoom in (+)")} onClick={() => p.view.zoomBy(0.5)}>
        <Plus size={13} />
      </IconButton>
      {p.children}
      <IconButton label={`${p.fitLabel} (0)`} onClick={p.view.fit} active={p.view.follow.mode === "fit"}>
        <Maximize2 size={12} />
      </IconButton>
    </div>
  );
}

export function FloatingTip(p: { x: number; y: number; flip: boolean; children: ReactNode }) {
  return (
    <div
      role="tooltip"
      className="pointer-events-none absolute z-20 w-max max-w-80 rounded-md bg-[var(--tooltip)] px-2.5 py-1.5 text-caption text-white shadow-[var(--tooltip-shadow)]"
      style={{
        left: p.x + 14,
        top: p.y + 16,
        transform: p.flip ? "translateX(calc(-100% - 28px))" : undefined,
      }}
    >
      {p.children}
    </div>
  );
}

export function MarkerDots<T>(p: {
  items: readonly T[];
  cy: number;
  plotW: number;
  px: (time: number) => number;
  keyOf: (item: T, index: number) => string | number;
  atOf: (item: T) => number;
  colorOf: (item: T) => string;
  hovered: T | null;
}) {
  return (
    <>
      {p.items.map((item, i) => {
        const x = p.px(p.atOf(item));
        if (x < -6 || x > p.plotW + 6) return null;
        return (
          <circle
            key={p.keyOf(item, i)}
            cx={x}
            cy={p.cy}
            r={p.hovered === item ? 5.5 : 4}
            fill={p.colorOf(item)}
            stroke="var(--page-canvas)"
            strokeWidth={2}
          />
        );
      })}
    </>
  );
}

export const DetailFact = ({ label, children }: { label: string; children: ReactNode }) => (
  <>
    <dt className="text-muted-foreground">{label}</dt>
    <dd className="tnum min-w-0 text-foreground">{children}</dd>
  </>
);

export function SideDetailAside(p: {
  label: string;
  width: string;
  reduceMotion: boolean;
  header: ReactNode;
  zoomTitle?: string;
  zoomLabel?: string;
  onZoom?: () => void;
  onClose: () => void;
  children: ReactNode;
}) {
  const { t } = useLocale();
  return (
    <motion.aside
      aria-label={p.label}
      initial={p.reduceMotion ? { opacity: 0 } : { opacity: 0, x: 16 }}
      animate={{ opacity: 1, x: 0 }}
      exit={p.reduceMotion ? { opacity: 0 } : { opacity: 0, x: 16 }}
      transition={{ duration: 0.16, ease: [0.2, 0.8, 0.2, 1] }}
      className={cx(
        "absolute inset-y-0 right-0 z-10 flex w-full flex-col border-l border-surface-border",
        "bg-surface shadow-[var(--floating-shadow)] xl:static xl:shadow-none",
        p.width,
      )}
    >
      <header className="flex shrink-0 items-start gap-3 px-4 pt-3.5 pb-3">
        <div className="min-w-0 flex-1">{p.header}</div>
        {p.onZoom && (
          <IconButton label={p.zoomLabel ?? p.zoomTitle ?? ""} onClick={p.onZoom}>
            <Crosshair size={14} />
          </IconButton>
        )}
        <CloseBtn onClick={p.onClose} label={t("关闭详情", "Close detail")} title={t("关闭 (Esc)", "Close (Esc)")} />
      </header>
      {p.children}
    </motion.aside>
  );
}
