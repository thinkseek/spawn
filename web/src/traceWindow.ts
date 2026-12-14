import { foldIdle, type TimeFold } from "./timeFold.ts";
import type { Follow } from "./timeWindow.ts";
import { spanEnd, type Span, type Trace } from "./trace.ts";
import type { Locale } from "./i18n.ts";

export const TRACE_MIN_GAP_MS = 10 * 60_000;
export const BREAK_PX = 24;

export function traceFold(
  trace: Trace,
  end: number,
  options: { minGap?: number; plotW?: number } = {},
): TimeFold {
  const minGap = options.minGap ?? TRACE_MIN_GAP_MS;
  const intervals: Array<readonly [number, number]> = [];
  for (const span of trace.spans) {
    const until = spanEnd(span, end);
    if (span.kind === "tool") intervals.push([span.start, until]);
    else intervals.push([span.start, span.start], [until, until]);
    for (const marker of span.markers) intervals.push([marker.at, marker.at]);
  }
  for (const marker of trace.markers) intervals.push([marker.at, marker.at]);
  const first = foldIdle(intervals, { minGap });
  if (!options.plotW || first.breaks.length === 0) return first;
  return foldIdle(intervals, { minGap, keep: breakKeep(first, options.plotW, minGap) });
}

export function breakKeep(fold: TimeFold, plotW: number, minGap = TRACE_MIN_GAP_MS): number {
  const count = fold.breaks.length;
  const active = Math.max(
    fold.blocks.reduce((sum, block) => sum + (block.to - block.from), 0),
    1_000,
  );
  const px = Math.min(BREAK_PX, (plotW * 0.3) / count);
  const exact = (px * active) / Math.max(plotW - count * px, 1);
  return 2 ** Math.floor(Math.log2(Math.max(Math.min(exact, minGap), 1)));
}

export function fitExecution(trace: Trace, selectedId: string | null = null): Span | null {
  let at = selectedId ? trace.byId.get(selectedId) : undefined;
  while (at) {
    if (at.kind === "execution") return at;
    at = at.parentId ? trace.byId.get(at.parentId) : undefined;
  }
  let open: Span | null = null;
  let last: Span | null = null;
  for (const span of trace.spans) {
    if (span.kind !== "execution") continue;
    if (!last || span.start >= last.start) last = span;
    if (span.end === null && (!open || span.start >= open.start)) open = span;
  }
  return open ?? last;
}

export function runPad(from: number, to: number): number {
  return Math.min(Math.max((to - from) * 0.05, 0), 60_000);
}

export function runWindow(run: Span, fold: TimeFold, end: number): Follow {
  const until = spanEnd(run, end);
  const pad = runPad(run.start, until);
  if (run.end === null) return { mode: "since", from: fold.fold(run.start - pad) };
  return { mode: "fixed", domain: { from: fold.fold(run.start - pad), to: fold.fold(until + pad) } };
}

export function spanCounts(trace: Trace, locale: Locale = "en"): string {
  const running = trace.spans.filter((span) => span.end === null).length;
  const done = trace.spans.length - running;
  const doneText = locale === "zh" ? `${done} 已完成` : `${done} done`;
  if (running === 0) return doneText;
  return `${locale === "zh" ? `${running} 运行中` : `${running} running`} · ${doneText}`;
}
