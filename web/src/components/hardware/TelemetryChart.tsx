import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type { KeyboardEvent, PointerEvent, ReactNode } from "react";
import { scaleLinear } from "d3-scale";
import { curveMonotoneX, line } from "d3-shape";

import {
  formatBucketLabel,
  formatCompactTokens,
  formatPct,
  isolatedIndices,
  nearestBucket,
  pctAxisScale,
  telemetryCoverage,
  usedOfTotalText,
  type HardwareSeriesPoint,
  type HardwareWindow,
} from "../../hardware";
import { cx, tr, type Locale } from "../ui";

export interface TelemetryChartProps {
  series: readonly HardwareSeriesPoint[];
  window: HardwareWindow;
  /** Bucket width of the answer (`step_ms`). */
  stepMs: number;
  locale: Locale;
  tokensScope: "fleet" | "node";
  /** The node the hardware lines are filtered to; null for the whole fleet. */
  selectedNode: string | null;
}

type SeriesKey = "cpu" | "mem" | "tokens";

const MARGIN = { top: 20, right: 46, bottom: 24, left: 40 } as const;
const TIP_WIDTH = 264;

const pickCpu = (pt: HardwareSeriesPoint) => pt.cpu_pct;
const pickMem = (pt: HardwareSeriesPoint) => pt.mem_used_pct;

const clampPct = (v: number) => Math.max(0, v);

/** The bucket width as people say it: "1 min", "30 min", "2 h". */
function stepText(stepMs: number, locale: Locale): string {
  const minutes = Math.round(stepMs / 60_000);
  if (minutes < 60) return tr(locale, `${minutes} 分钟`, `${minutes} min`);
  const hours = Math.round(minutes / 6) / 10;
  return tr(locale, `${hours} 小时`, `${hours} h`);
}

/** A bar whose top corners are rounded and whose foot sits on the baseline. */
function barPath(x: number, y: number, w: number, h: number, radius: number): string {
  const r = Math.max(0, Math.min(radius, w / 2, h));
  return `M${x},${y + h}V${y + r}Q${x},${y} ${x + r},${y}H${x + w - r}Q${x + w},${y} ${x + w},${y + r}V${y + h}Z`;
}

function lastValue(series: readonly HardwareSeriesPoint[], pick: (pt: HardwareSeriesPoint) => number | null) {
  for (let i = series.length - 1; i >= 0; i -= 1) {
    const v = pick(series[i]!);
    if (v !== null) return { index: i, value: v };
  }
  return null;
}

/** Track an element's content width (ResizeObserver), 0 before the first layout. */
function useWidth<T extends HTMLElement>() {
  const ref = useRef<T | null>(null);
  const [width, setWidth] = useState(0);
  useLayoutEffect(() => {
    const el = ref.current;
    if (!el) return;
    setWidth(el.clientWidth);
    const observer = new ResizeObserver((entries) => {
      const next = Math.round(entries[0]?.contentRect.width ?? el.clientWidth);
      setWidth((prev) => (prev === next ? prev : next));
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);
  return [ref, width] as const;
}

function Swatch({ kind }: { kind: SeriesKey }) {
  if (kind === "tokens") {
    return (
      <span aria-hidden="true" className="relative inline-flex h-2.5 w-2 shrink-0 items-end">
        <span className="absolute inset-0 rounded-t-[2px] bg-hw-tokens opacity-40" />
        <span className="absolute inset-x-0 top-0 h-[2px] rounded-t-[2px] bg-hw-tokens" />
      </span>
    );
  }
  return (
    <span
      aria-hidden="true"
      className={cx("inline-flex h-[3px] w-3.5 shrink-0 rounded-full", kind === "cpu" ? "bg-hw-cpu" : "bg-hw-mem")}
    />
  );
}

function SeriesPill({
  kind,
  label,
  value,
  on,
  empty,
  title,
  locale,
  onToggle,
}: {
  kind: SeriesKey;
  locale: Locale;
  label: string;
  value: string | null;
  on: boolean;
  empty: boolean;
  title: string;
  onToggle: () => void;
}) {
  return (
    <button
      type="button"
      aria-pressed={on}
      title={title}
      onClick={onToggle}
      className={cx(
        "inline-flex h-7 min-w-0 max-w-full shrink-0 items-center gap-1.5 rounded-full px-2.5 text-caption font-medium transition-[color,background-color,box-shadow] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-ring",
        on
          ? "bg-surface text-foreground shadow-btn hover:bg-surface-hover"
          : "bg-transparent text-faint-foreground shadow-hairline hover:text-muted-foreground",
      )}
    >
      <span className={cx("inline-flex items-center", !on && "opacity-35")}>
        <Swatch kind={kind} />
      </span>
      <span className={cx("truncate", !on && "line-through decoration-1")}>{label}</span>
      {(empty || value !== null) && (
        <span className={cx("tnum shrink-0", on ? "text-muted-foreground" : "text-faint-foreground")}>
          {empty ? tr(locale, "无数据", "no data") : value}
        </span>
      )}
    </button>
  );
}

function TipRow({
  kind,
  label,
  value,
  detail,
}: {
  kind: SeriesKey;
  label: string;
  value: string;
  detail: ReactNode;
}) {
  return (
    <div className="grid grid-cols-[auto_1fr_auto] items-center gap-x-2 gap-y-0.5">
      <Swatch kind={kind} />
      <span className="min-w-0 truncate text-muted-foreground">{label}</span>
      <span className="tnum text-right font-semibold text-foreground">{value}</span>
      {detail && (
        <span className="tnum col-span-2 col-start-2 min-w-0 break-words text-micro text-faint-foreground">
          {detail}
        </span>
      )}
    </div>
  );
}

/**
 * The page's hero: CPU % and memory % as lines on a shared 0–100 % left
 * axis, the window's tokens as quiet bars on a compact right axis, one
 * bucket per `step_ms`. A missing reading breaks its line rather than
 * dropping to zero; a lone reading gets a dot. Pills above toggle each
 * series; a full-height crosshair and an edge-aware tooltip read one
 * bucket (pointer, touch, or ←/→ once focused). With 0–2 sampled buckets
 * (the 1-minute sampler just started) a capsule says so.
 */
export function TelemetryChart({ series, window, stepMs, locale, tokensScope, selectedNode }: TelemetryChartProps) {
  const [wrapRef, width] = useWidth<HTMLDivElement>();
  const [visible, setVisible] = useState<Record<SeriesKey, boolean>>({ cpu: true, mem: true, tokens: true });
  const [hover, setHover] = useState<number | null>(null);

  const step = stepMs > 0 ? stepMs : 60_000;
  const coverage = useMemo(() => telemetryCoverage(series), [series]);
  const height = width > 0 && width < 520 ? 236 : 304;
  const innerW = Math.max(0, width - MARGIN.left - MARGIN.right);
  const innerH = height - MARGIN.top - MARGIN.bottom;

  const tokensLabel =
    tokensScope === "fleet" && selectedNode !== null
      ? tr(locale, "Token（全集群）", "Tokens (Fleet)")
      : tr(locale, "Token", "Tokens");
  const labels: Record<SeriesKey, string> = {
    cpu: "CPU %",
    mem: tr(locale, "内存 %", "Memory %"),
    tokens: tokensLabel,
  };

  const geometry = useMemo(() => {
    const first = series[0]?.at_ms ?? 0;
    const last = series[series.length - 1]?.at_ms ?? first;
    const x = scaleLinear().domain([first, last + step]).range([0, innerW]);
    const pctAxis = pctAxisScale(series, { cpu: visible.cpu, mem: visible.mem });
    const yPct = scaleLinear().domain([0, pctAxis.max]).range([innerH, 0]);
    // Headroom keeps the tallest bar under half the plot so the bars stay a
    // background layer under the lines.
    const yTok = scaleLinear()
      .domain([0, coverage.hasTokens ? coverage.maxTokens * 2.1 : 1])
      .range([innerH, 0])
      .nice(4);
    const center = (pt: HardwareSeriesPoint) => x(pt.at_ms + step / 2);
    const band = Math.max(0, x(first + step) - x(first));
    const barW = Math.max(1, Math.min(22, band * 0.72, band - 2));
    const cpuPath =
      line<HardwareSeriesPoint>()
        .defined((pt) => pt.cpu_pct !== null)
        .x(center)
        .y((pt) => yPct(clampPct(pt.cpu_pct ?? 0)))
        .curve(curveMonotoneX)(series as HardwareSeriesPoint[]) ?? "";
    const memPath =
      line<HardwareSeriesPoint>()
        .defined((pt) => pt.mem_used_pct !== null)
        .x(center)
        .y((pt) => yPct(clampPct(pt.mem_used_pct ?? 0)))
        .curve(curveMonotoneX)(series as HardwareSeriesPoint[]) ?? "";
    // X labels on whole buckets, counted back from the newest so the right
    // edge always says "now".
    const maxTicks = Math.max(2, Math.floor(innerW / (window === "7d" ? 92 : 64)));
    const every = Math.max(1, Math.ceil(series.length / maxTicks));
    // Each label's span after edge anchoring; walking right to left, a label
    // that would crowd the one kept to its right is dropped.
    const labelW = window === "7d" ? 68 : 34;
    const xTicks: { pt: HardwareSeriesPoint; i: number; at: number; anchor: "start" | "middle" | "end" }[] = [];
    let leftEdge = Number.POSITIVE_INFINITY;
    for (let i = series.length - 1; i >= 0; i -= 1) {
      if ((series.length - 1 - i) % every !== 0) continue;
      const pt = series[i]!;
      const at = center(pt);
      const anchor = at < labelW / 2 ? "start" : at > innerW - labelW / 2 ? "end" : "middle";
      const left = anchor === "start" ? at : anchor === "end" ? at - labelW : at - labelW / 2;
      const right = left + labelW;
      if (right + 10 > leftEdge) continue;
      xTicks.push({ pt, i, at, anchor });
      leftEdge = left;
    }
    return { x, yPct, yTok, pctAxis, center, barW, cpuPath, memPath, xTicks };
  }, [series, step, innerW, innerH, coverage.hasTokens, coverage.maxTokens, window, visible.cpu, visible.mem]);

  const dots = useMemo(() => {
    const cpu = new Set(isolatedIndices(series, pickCpu));
    const mem = new Set(isolatedIndices(series, pickMem));
    const lastCpu = lastValue(series, pickCpu);
    const lastMem = lastValue(series, pickMem);
    if (lastCpu) cpu.add(lastCpu.index);
    if (lastMem) mem.add(lastMem.index);
    return { cpu: [...cpu], mem: [...mem], lastCpu, lastMem };
  }, [series]);

  const toggle = (key: SeriesKey) => setVisible((prev) => ({ ...prev, [key]: !prev[key] }));

  const onPointer = (event: PointerEvent<SVGRectElement>) => {
    const rect = event.currentTarget.getBoundingClientRect();
    const px = event.clientX - rect.left;
    const idx = nearestBucket(series, geometry.x.invert(px) - step / 2);
    setHover(idx < 0 ? null : idx);
  };
  const onKey = (event: KeyboardEvent<SVGSVGElement>) => {
    if (series.length === 0) return;
    if (event.key === "ArrowLeft" || event.key === "ArrowRight") {
      event.preventDefault();
      const delta = event.key === "ArrowLeft" ? -1 : 1;
      setHover((prev) => Math.max(0, Math.min(series.length - 1, (prev ?? series.length - 1) + delta)));
    } else if (event.key === "Escape") {
      setHover(null);
    }
  };

  const hovered = hover !== null ? (series[hover] ?? null) : null;
  const hoverX = hovered ? MARGIN.left + geometry.center(hovered) : 0;
  const tipW = Math.min(TIP_WIDTH, Math.max(0, width - 8));
  let tipLeft = hoverX + 14;
  if (tipLeft + tipW > width - 4) tipLeft = hoverX - 14 - tipW;
  tipLeft = Math.max(4, Math.min(tipLeft, width - tipW - 4));

  const totalTokens = useMemo(() => series.reduce((sum, pt) => sum + pt.tokens, 0), [series]);
  const tokenTicks = coverage.hasTokens ? geometry.yTok.ticks(4) : [0];
  const tokensTitle =
    tokensScope === "fleet"
      ? tr(
          locale,
          "Token 来自账本，按整个集群统计；不按单机进程归因",
          "Tokens come from the ledger and count the whole fleet; they are not attributed to one node's processes",
        )
      : tr(locale, "该节点的 Token", "This node's tokens");

  const summary = tr(
    locale,
    `CPU 当前 ${formatPct(dots.lastCpu?.value)}，内存当前 ${formatPct(dots.lastMem?.value)}，窗口 Token ${formatCompactTokens(totalTokens)}。`,
    `CPU now ${formatPct(dots.lastCpu?.value)}, memory now ${formatPct(dots.lastMem?.value)}, ${formatCompactTokens(totalTokens)} tokens in the window.`,
  );

  return (
    <div className="flex min-w-0 flex-col gap-3">
      <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-2">
        <div role="group" aria-label={tr(locale, "显示的序列", "Shown series")} className="flex min-w-0 flex-wrap gap-1.5">
          <SeriesPill
            kind="cpu"
            label={labels.cpu}
            value={null}
            locale={locale}
            on={visible.cpu}
            empty={!coverage.hasCpu}
            title={tr(locale, "CPU 使用率（按核数加权）· 点击显示/隐藏", "CPU usage (core-weighted) · click to show/hide")}
            onToggle={() => toggle("cpu")}
          />
          <SeriesPill
            kind="mem"
            label={labels.mem}
            value={null}
            locale={locale}
            on={visible.mem}
            empty={!coverage.hasMem}
            title={tr(locale, "内存占用率 · 点击显示/隐藏", "Memory used · click to show/hide")}
            onToggle={() => toggle("mem")}
          />
          <SeriesPill
            kind="tokens"
            label={labels.tokens}
            value={formatCompactTokens(totalTokens)}
            locale={locale}
            on={visible.tokens}
            empty={!coverage.hasTokens}
            title={`${tokensTitle} · ${tr(locale, "点击显示/隐藏", "click to show/hide")}`}
            onToggle={() => toggle("tokens")}
          />
        </div>
        {coverage.phase === "warming" && (
          <span
            role="status"
            title={tr(
              locale,
              "控制面每分钟采样一次各节点；曲线会随采样累积逐步成形",
              "The control plane samples every node once a minute; the lines fill in as samples accumulate",
            )}
            className="ml-auto inline-flex min-w-0 max-w-full items-center gap-1.5 rounded-full bg-info-tint px-2.5 py-1 text-caption text-info"
          >
            <span aria-hidden="true" className="relative flex size-1.5 shrink-0">
              <span className="absolute inline-flex size-full animate-spawn-pulse rounded-full bg-info" />
            </span>
            <span className="tnum min-w-0 break-words">
              {tr(
                locale,
                `1 分钟后台采样预热中 · 已有 ${coverage.totalSamples} 个采样点`,
                `Warming 1-min telemetry ring · ${coverage.totalSamples} sample${coverage.totalSamples === 1 ? "" : "s"}`,
              )}
            </span>
          </span>
        )}
      </div>

      <div ref={wrapRef} className="relative min-w-0" style={{ height }}>
        <p className="sr-only">{summary}</p>
        {width > 0 && (
          <svg
            width={width}
            height={height}
            role="img"
            aria-label={tr(locale, "CPU、内存与 Token 趋势", "CPU, memory and token trend")}
            tabIndex={0}
            onKeyDown={onKey}
            onBlur={() => setHover(null)}
            className="block overflow-visible rounded-control outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <g transform={`translate(${MARGIN.left},${MARGIN.top})`}>
              {/* Axis captions above each y axis. */}
              <text x={-8} y={-9} textAnchor="end" className="fill-faint-foreground text-micro">
                %
              </text>
              {visible.tokens && (
                <text x={innerW + 6} y={-9} textAnchor="start" className="fill-faint-foreground text-micro">
                  {tr(locale, "Token", "tok")}
                </text>
              )}

              {/* Grid + left axis (0–100 % by default, expanding above 100%). */}
              {geometry.pctAxis.ticks.map((tick) => (
                <g key={tick} transform={`translate(0,${geometry.yPct(tick)})`}>
                  {(!geometry.pctAxis.over100 || tick !== 100) && (
                    <line x1={0} x2={innerW} className={tick === 0 ? "stroke-border-strong" : "stroke-border"} strokeWidth={1} shapeRendering="crispEdges" />
                  )}
                  <text x={-8} dy="0.32em" textAnchor="end" className="tnum fill-faint-foreground text-micro">
                    {tick}%
                  </text>
                </g>
              ))}
              {geometry.pctAxis.over100 && (
                <line x1={0} x2={innerW} y1={geometry.yPct(100)} y2={geometry.yPct(100)} className="stroke-border-strong" strokeWidth={1} strokeDasharray="3 3" shapeRendering="crispEdges" />
              )}

              {/* Right axis (tokens, compact). */}
              {visible.tokens &&
                tokenTicks.map((tick) => (
                  <text
                    key={tick}
                    x={innerW + 6}
                    y={geometry.yTok(tick)}
                    dy="0.32em"
                    textAnchor="start"
                    className="tnum fill-faint-foreground text-micro"
                  >
                    {formatCompactTokens(tick)}
                  </text>
                ))}

              {/* X axis labels on whole buckets. */}
              {geometry.xTicks.map(({ pt, i, at, anchor }) => {
                return (
                  <text
                    key={i}
                    x={at}
                    y={innerH + 16}
                    textAnchor={anchor}
                    className="tnum fill-faint-foreground text-micro"
                  >
                    {formatBucketLabel(pt.at_ms, window)}
                  </text>
                );
              })}

              {/* Tokens: a quiet bar layer under the lines. */}
              {visible.tokens && coverage.hasTokens && (
                <g aria-hidden="true">
                  {series.map((pt, i) => {
                    if (pt.tokens <= 0) return null;
                    const y = geometry.yTok(pt.tokens);
                    const h = Math.max(1.5, innerH - y);
                    const bx = geometry.center(pt) - geometry.barW / 2;
                    const active = hover === i;
                    return (
                      <g key={pt.at_ms}>
                        <path
                          d={barPath(bx, innerH - h, geometry.barW, h, 3)}
                          className="fill-hw-tokens transition-[fill-opacity] duration-150"
                          style={{ fillOpacity: active ? "var(--hw-bar-opacity-hover)" : "var(--hw-bar-opacity)" }}
                        />
                        {geometry.barW >= 3 && h >= 3 && (
                          <path
                            d={barPath(bx, innerH - h, geometry.barW, Math.min(2, h), 2)}
                            className="fill-hw-tokens"
                            fillOpacity={active ? 0.9 : 0.5}
                          />
                        )}
                      </g>
                    );
                  })}
                </g>
              )}

              {/* Lines: a missing reading breaks the line, never a fake zero. */}
              {visible.mem && geometry.memPath && (
                <path
                  d={geometry.memPath}
                  fill="none"
                  className="stroke-hw-mem"
                  strokeWidth={2}
                  strokeLinejoin="round"
                  strokeLinecap="round"
                />
              )}
              {visible.cpu && geometry.cpuPath && (
                <path
                  d={geometry.cpuPath}
                  fill="none"
                  className="stroke-hw-cpu"
                  strokeWidth={2}
                  strokeLinejoin="round"
                  strokeLinecap="round"
                />
              )}
              {visible.mem &&
                dots.mem.map((i) => {
                  const pt = series[i]!;
                  return (
                    <circle
                      key={`m${i}`}
                      cx={geometry.center(pt)}
                      cy={geometry.yPct(clampPct(pt.mem_used_pct ?? 0))}
                      r={3.5}
                      className="fill-hw-mem stroke-surface"
                      strokeWidth={2}
                    />
                  );
                })}
              {visible.cpu &&
                dots.cpu.map((i) => {
                  const pt = series[i]!;
                  return (
                    <circle
                      key={`c${i}`}
                      cx={geometry.center(pt)}
                      cy={geometry.yPct(clampPct(pt.cpu_pct ?? 0))}
                      r={3.5}
                      className="fill-hw-cpu stroke-surface"
                      strokeWidth={2}
                    />
                  );
                })}

              {coverage.phase === "empty" && (
                <text
                  x={innerW / 2}
                  y={innerH / 2}
                  textAnchor="middle"
                  className="fill-faint-foreground text-caption"
                >
                  {tr(locale, "此时间窗内尚无 CPU / 内存采样", "No CPU / memory samples in this window yet")}
                </text>
              )}

              {/* Crosshair + hovered markers. */}
              {hovered && (
                <g pointerEvents="none">
                  <line
                    x1={geometry.center(hovered)}
                    x2={geometry.center(hovered)}
                    y1={0}
                    y2={innerH}
                    className="stroke-border-strong"
                    strokeWidth={1}
                    shapeRendering="crispEdges"
                  />
                  {visible.mem && hovered.mem_used_pct !== null && (
                    <circle
                      cx={geometry.center(hovered)}
                      cy={geometry.yPct(clampPct(hovered.mem_used_pct))}
                      r={4.5}
                      className="fill-hw-mem stroke-surface"
                      strokeWidth={2}
                    />
                  )}
                  {visible.cpu && hovered.cpu_pct !== null && (
                    <circle
                      cx={geometry.center(hovered)}
                      cy={geometry.yPct(clampPct(hovered.cpu_pct))}
                      r={4.5}
                      className="fill-hw-cpu stroke-surface"
                      strokeWidth={2}
                    />
                  )}
                </g>
              )}

              {/* Hit area larger than any mark. */}
              <rect
                width={innerW}
                height={innerH}
                fill="transparent"
                style={{ touchAction: "pan-y" }}
                onPointerMove={onPointer}
                onPointerDown={onPointer}
                onPointerLeave={() => setHover(null)}
              />
            </g>
          </svg>
        )}

        {hovered && width > 0 && (
          <div
            role="tooltip"
            className="pointer-events-none absolute z-10 flex flex-col gap-2 rounded-control bg-surface px-3 py-2.5 text-caption shadow-overlay"
            style={{ left: tipLeft, top: MARGIN.top + 2, width: tipW }}
          >
            <div className="flex min-w-0 items-baseline gap-2">
              <span className="tnum min-w-0 truncate font-semibold text-foreground">
                {formatBucketLabel(hovered.at_ms, window)}
                <span className="font-normal text-faint-foreground"> · {stepText(step, locale)}</span>
              </span>
              <span className="tnum ml-auto shrink-0 text-micro text-faint-foreground">
                {tr(locale, `${hovered.samples} 个采样`, `${hovered.samples} sample${hovered.samples === 1 ? "" : "s"}`)}
              </span>
            </div>
            {visible.cpu && (
              <TipRow
                kind="cpu"
                label={labels.cpu}
                value={formatPct(hovered.cpu_pct)}
                detail={hovered.load1 !== null ? `load1 ${hovered.load1.toFixed(1)}` : null}
              />
            )}
            {visible.mem && (
              <TipRow
                kind="mem"
                label={labels.mem}
                value={formatPct(hovered.mem_used_pct)}
                detail={
                  hovered.mem_used_bytes !== null || hovered.mem_total_bytes !== null
                    ? usedOfTotalText(hovered.mem_used_bytes, hovered.mem_total_bytes)
                    : null
                }
              />
            )}
            {visible.tokens && (
              <TipRow
                kind="tokens"
                label={labels.tokens}
                value={hovered.tokens > 0 ? `${formatCompactTokens(hovered.tokens)} · $${hovered.usd.toFixed(2)}` : "0"}
                detail={
                  hovered.tokens > 0 ? (
                    <>
                      {tr(locale, "输入", "in")} {formatCompactTokens(hovered.input_tokens)} · {tr(locale, "输出", "out")}{" "}
                      {formatCompactTokens(hovered.output_tokens)} · {tr(locale, "缓存", "cache")}{" "}
                      {formatCompactTokens(hovered.cache_tokens)}
                    </>
                  ) : null
                }
              />
            )}
          </div>
        )}
      </div>
    </div>
  );
}
