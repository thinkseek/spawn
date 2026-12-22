import { useRef, useState } from "react";

import { useElementWidth } from "../../hooks/useCommon";
import { formatPercent, percentChange, ratchet, type Direction, type MetricPoint } from "../../rsi";
import { cx, useLocale } from "../ui";
import { formatMetric, formatNumber } from "./Phase";

interface MetricChartProps {
  points: MetricPoint[];
  unit: string;
  direction: Direction;
  target: number | null;
  height?: number;
}

const PAD_LEFT = 48;
const PAD_RIGHT = 14;
const PAD_TOP = 14;
const PAD_BOTTOM = 24;

function niceTicks(low: number, high: number, count = 4): number[] {
  const span = high - low;
  const raw = span / count;
  const power = 10 ** Math.floor(Math.log10(raw));
  const step =
    [1, 2, 2.5, 5, 10].map((m) => m * power).find((s) => s >= raw) ??
    10 * power;
  const first = Math.ceil(low / step) * step;
  const ticks: number[] = [];
  for (let tick = first; tick <= high + step * 1e-6; tick += step) {
    ticks.push(Number(tick.toPrecision(12)));
  }
  return ticks;
}

/**
 * The ratchet: a step line through the landed values, with every landing
 * (a landed task's metric line) as a point. The target is a dashed rule.
 */
export function MetricChart(p: MetricChartProps) {
  const { points, unit, direction, target, height = 196 } = p;
  const { t } = useLocale();
  const ref = useRef<HTMLDivElement>(null);
  const width = useElementWidth(ref);
  const [hover, setHover] = useState<number | null>(null);
  const series = ratchet(points);

  // A chart is drawn for landed values only; the caller shows none without.
  if (series.points.length === 0 || series.start === null) return null;

  const { steps, start } = series;
  const usable = series.points;
  const slots = usable.length;

  const values = [
    ...steps,
    ...usable.flatMap((point) =>
      [point.baseline, point.candidate].filter(
        (value): value is number => value !== null,
      ),
    ),
    ...(target !== null ? [target] : []),
  ];
  let low = Math.min(...values);
  let high = Math.max(...values);
  if (high - low < 1e-9) {
    const pad = Math.abs(high) * 0.1 || 1;
    low -= pad;
    high += pad;
  } else {
    const pad = (high - low) * 0.12;
    low -= pad;
    high += pad;
  }

  const plotWidth = Math.max(0, width - PAD_LEFT - PAD_RIGHT);
  const band = plotWidth / (slots + 1);
  const x = (slot: number) => PAD_LEFT + band * (slot + 0.5);
  const y = (value: number) =>
    PAD_TOP + ((high - value) / (high - low)) * (height - PAD_TOP - PAD_BOTTOM);
  const bottom = height - PAD_BOTTOM;
  const right = width - PAD_RIGHT;

  let line = `M ${x(0)} ${y(steps[0])}`;
  for (let slot = 1; slot < steps.length; slot += 1) {
    line += ` H ${x(slot)}`;
    if (steps[slot] !== steps[slot - 1]) line += ` V ${y(steps[slot])}`;
  }
  line += ` H ${right}`;
  const area = `${line} V ${bottom} H ${x(0)} Z`;

  const ticks = niceTicks(low, high, height < 170 ? 3 : 4);
  const maxLabels = Math.max(1, Math.floor(plotWidth / 46));
  const every = Math.ceil(slots / maxLabels);
  const radius = slots > 40 ? 2.5 : slots > 16 ? 3.25 : 4;

  const hovered = hover !== null ? usable[hover] : null;
  const hoverChange = hovered
    ? percentChange(hovered.baseline, hovered.candidate)
    : null;

  return (
    <div ref={ref} className="relative select-none" style={{ height }}>
      {width > 0 && (
        <svg
          width={width}
          height={height}
          role="img"
          aria-label={t(
            `已落地指标走势，${direction === "lower" ? "越低越好" : "越高越好"}`,
            `Landed metric values, ${direction} is better`,
          )}
          onMouseLeave={() => setHover(null)}
          onMouseMove={(event) => {
            const box = event.currentTarget.getBoundingClientRect();
            const slot = Math.round((event.clientX - box.left - PAD_LEFT) / band - 0.5);
            setHover(slot >= 1 && slot <= slots ? slot - 1 : null);
          }}
        >
          <defs>
            <linearGradient id="ratchet-fill" x1="0" x2="0" y1="0" y2="1">
              <stop offset="0%" stopColor="var(--chart-line)" stopOpacity="0.14" />
              <stop offset="100%" stopColor="var(--chart-line)" stopOpacity="0" />
            </linearGradient>
          </defs>

          {ticks.map((tick) => (
            <g key={tick}>
              <line
                x1={PAD_LEFT}
                x2={right}
                y1={y(tick)}
                y2={y(tick)}
                className="stroke-surface-border"
              />
              <text
                x={PAD_LEFT - 8}
                y={y(tick) + 3.5}
                textAnchor="end"
                className="tnum fill-faint-foreground text-[11px]"
              >
                {formatNumber(tick)}
              </text>
            </g>
          ))}

          {target !== null && (
            <g>
              <line
                x1={PAD_LEFT}
                x2={right}
                y1={y(target)}
                y2={y(target)}
                className="stroke-success/70"
                strokeDasharray="4 4"
              />
              <text
                x={right - 2}
                y={y(target) - 5}
                textAnchor="end"
                className="tnum fill-success text-[11px] font-medium"
              >
                {t(`目标 ${formatMetric(target, unit)}`, `target ${formatMetric(target, unit)}`)}
              </text>
            </g>
          )}

          {hover !== null && (
            <rect
              x={x(hover + 1) - band / 2}
              y={PAD_TOP}
              width={band}
              height={bottom - PAD_TOP}
              className="fill-foreground/[0.05]"
            />
          )}

          <path d={area} fill="url(#ratchet-fill)" />
          <path
            d={line}
            fill="none"
            className="stroke-chart-line"
            strokeWidth={1.75}
            strokeLinejoin="round"
          />
          <circle
            cx={x(0)}
            cy={y(steps[0])}
            r={3}
            className="fill-chart-line"
          />

          {usable.map((point, index) => {
            const value = point.candidate ?? point.baseline;
            if (value === null) return null;
            return (
              <circle
                key={`${point.task}-${index}`}
                cx={x(index + 1)}
                cy={y(value)}
                r={hover === index ? radius + 1.5 : radius}
                strokeWidth={2}
                className="fill-success stroke-page-canvas"
              />
            );
          })}

          <line
            x1={PAD_LEFT}
            x2={right}
            y1={bottom}
            y2={bottom}
            className="stroke-border-strong"
          />
          <text
            x={x(0)}
            y={height - 7}
            textAnchor="middle"
            className="fill-faint-foreground text-[11px]"
          >
            {t("起点", "start")}
          </text>
          {usable.map((point, index) =>
            (slots - 1 - index) % every === 0 ? (
              <text
                key={`label-${point.task}-${index}`}
                x={x(index + 1)}
                y={height - 7}
                textAnchor="middle"
                className={cx(
                  "tnum text-[11px]",
                  hover === index ? "fill-foreground" : "fill-faint-foreground",
                )}
              >
                {`T${point.task}`}
              </text>
            ) : null,
          )}
        </svg>
      )}

      {hovered && hover !== null && (
        <div
          className="pointer-events-none absolute z-10 w-48 rounded-md border border-border-strong bg-surface-raised px-3 py-2 text-caption shadow-[var(--floating-shadow)]"
          style={{
            top: 4,
            left: Math.min(
              Math.max(0, x(hover + 1) + 12),
              Math.max(0, width - 196),
            ),
          }}
        >
          <div className="mb-1 flex items-center justify-between">
            <span className="tnum font-medium text-foreground">{t(`任务 #${hovered.task}`, `Task #${hovered.task}`)}</span>
            <span className="text-success">{t("已落地", "landed")}</span>
          </div>
          {[
            [t("候选", "Candidate"), formatMetric(hovered.candidate, unit)],
            [t("基线", "Baseline"), formatMetric(hovered.baseline, unit)],
            [t("变化", "Change"), formatPercent(hoverChange)],
          ].map(([label, value]) => (
            <div key={label} className="flex items-baseline justify-between gap-3">
              <span className="text-muted-foreground">{label}</span>
              <span className="tnum text-foreground">{value}</span>
            </div>
          ))}
        </div>
      )}
      <span className="sr-only">
        {t(
          `起点 ${formatMetric(start, unit)}，最佳 ${formatMetric(series.best, unit)}。`,
          `Started at ${formatMetric(start, unit)}, best ${formatMetric(series.best, unit)}.`,
        )}
      </span>
    </div>
  );
}
