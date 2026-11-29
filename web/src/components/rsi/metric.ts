import type { MetricPoint } from "../../rsi";

export interface Ratchet {
  /** Landings that carry a value, oldest first. */
  points: MetricPoint[];
  /** Baseline before the first landing. */
  start: number | null;
  /** Best landed value after each point; index 0 is `start`. */
  steps: number[];
  /** Current baseline value (last step). */
  best: number | null;
}

/** The ratchet of one metric: where it started and every landing since. */
export function ratchet(all: MetricPoint[]): Ratchet {
  const points = all.filter(
    (point) => point.candidate !== null || point.baseline !== null,
  );
  if (points.length === 0) {
    return { points, start: null, steps: [], best: null };
  }
  // Every point is a landing: each moves the baseline to its value.
  const start = points[0].baseline ?? points[0].candidate ?? 0;
  const steps: number[] = [start];
  for (const point of points) {
    steps.push(point.candidate ?? steps[steps.length - 1]);
  }
  return { points, start, steps, best: steps[steps.length - 1] };
}

/** Signed change from `start` to `value`, in percent. */
export function percentChange(
  start: number | null,
  value: number | null,
): number | null {
  if (start === null || value === null || start === 0) return null;
  return ((value - start) / Math.abs(start)) * 100;
}

export function formatPercent(change: number | null): string {
  if (change === null || !Number.isFinite(change)) return "—";
  if (Math.abs(change) < 0.05) return "0%";
  return `${change > 0 ? "+" : "−"}${Math.abs(change).toFixed(1)}%`;
}
