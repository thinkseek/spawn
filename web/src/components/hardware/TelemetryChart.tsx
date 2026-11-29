import { scaleLinear, scaleTime } from "d3-scale";
import { curveMonotoneX, line } from "d3-shape";

import type { HardwareSeriesPoint, HardwareWindow } from "../../hardware";

export interface TelemetryChartProps {
  series: readonly HardwareSeriesPoint[];
  window: HardwareWindow;
  locale: "zh" | "en";
  tokensScope: "fleet" | "node";
}

/**
 * Unified CPU % + Memory % + Token hybrid dual-axis SVG chart placeholder;
 * refined on Mac24 with responsive interactive tooltips and toggle pills.
 */
export function TelemetryChart({ series }: TelemetryChartProps) {
  const times = series.map((pt) => new Date(pt.at_ms));
  const x = scaleTime()
    .domain(times.length >= 2 ? [times[0]!, times[times.length - 1]!] : [new Date(0), new Date(60_000)])
    .range([0, 600]);
  const y = scaleLinear().domain([0, 100]).range([200, 0]);
  const cpuLine = line<HardwareSeriesPoint>()
    .defined((pt) => pt.cpu_pct !== null)
    .x((pt) => x(new Date(pt.at_ms)))
    .y((pt) => y(pt.cpu_pct ?? 0))
    .curve(curveMonotoneX);

  return (
    <svg viewBox="0 0 600 200" className="h-64 w-full" aria-label="CPU, memory and token chart">
      <path d={cpuLine(series as HardwareSeriesPoint[]) ?? ""} fill="none" stroke="currentColor" strokeWidth={2} />
    </svg>
  );
}
