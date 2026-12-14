export interface Break {
  at: number;
  from: number;
  to: number;
}

export interface TimeFold {
  fold: (time: number) => number;
  unfold: (folded: number) => number;
  breaks: Break[];
  keep: number;
  blocks: Array<{ from: number; to: number }>;
}

export const LINEAR: TimeFold = {
  fold: (time) => time,
  unfold: (folded) => folded,
  breaks: [],
  keep: 0,
  blocks: [],
};

export const MIN_GAP_MS = 30 * 60_000;

export function foldIdle(
  intervals: ReadonlyArray<readonly [number, number]>,
  options: { minGap?: number; keep?: number } = {},
): TimeFold {
  const minGap = options.minGap ?? MIN_GAP_MS;
  const sorted = intervals
    .map(([from, to]) => [from, Math.max(from, to)] as const)
    .filter(([from, to]) => Number.isFinite(from) && Number.isFinite(to))
    .sort((a, b) => a[0] - b[0]);
  if (sorted.length === 0) return LINEAR;

  const blocks: Array<{ from: number; to: number }> = [];
  for (const [from, to] of sorted) {
    const last = blocks.at(-1);
    if (last && from - last.to < minGap) last.to = Math.max(last.to, to);
    else blocks.push({ from, to });
  }
  if (blocks.length === 1) return { ...LINEAR, blocks };

  const active = blocks.reduce((sum, block) => sum + (block.to - block.from), 0);
  const keep = options.keep ?? Math.min(Math.max(active * 0.03, 2 * 60_000), 30 * 60_000);

  const removed: number[] = [0];
  const breaks: Break[] = [];
  for (let i = 1; i < blocks.length; i += 1) {
    const from = blocks[i - 1].to;
    const to = blocks[i].from;
    breaks.push({ at: from - removed[i - 1], from, to });
    removed.push(removed[i - 1] + Math.max(0, to - from - keep));
  }

  const fold = (time: number): number => {
    let i = 0;
    while (i + 1 < blocks.length && blocks[i + 1].from <= time) i += 1;
    const block = blocks[i];
    if (time <= block.to || i === blocks.length - 1) return time - removed[i];
    const gap = blocks[i + 1].from - block.to;
    return block.to - removed[i] + ((time - block.to) / gap) * Math.min(gap, keep);
  };

  const unfold = (folded: number): number => {
    let i = 0;
    while (i + 1 < blocks.length && blocks[i + 1].from - removed[i + 1] <= folded) i += 1;
    const block = blocks[i];
    const blockEnd = block.to - removed[i];
    if (folded <= blockEnd || i === blocks.length - 1) return folded + removed[i];
    const gap = blocks[i + 1].from - block.to;
    return block.to + ((folded - blockEnd) / Math.min(gap, keep)) * gap;
  };

  return { fold, unfold, breaks, keep, blocks };
}

export function foldIdleSteady(
  intervals: ReadonlyArray<readonly [number, number]>,
  options: { minGap?: number; keep?: number } = {},
): TimeFold {
  const first = foldIdle(intervals, options);
  if (first.breaks.length === 0 || options.keep !== undefined) return first;
  return foldIdle(intervals, { ...options, keep: 2 ** Math.floor(Math.log2(Math.max(first.keep, 1))) });
}

export function sameFoldMap(a: TimeFold, b: TimeFold): boolean {
  if (a === b || (a.breaks.length === 0 && b.breaks.length === 0)) return true;
  if (a.keep !== b.keep || a.breaks.length !== b.breaks.length) return false;
  const last = a.breaks.length - 1;
  return a.breaks.every(
    (item, i) =>
      item.from === b.breaks[i].from &&
      (item.to === b.breaks[i].to || (i === last && liveInstant(a) && liveInstant(b))),
  );
}

function liveInstant(fold: TimeFold): boolean {
  const block = fold.blocks.at(-1);
  return !!block && block.from === block.to;
}

export function breakLabel(item: Break, locale: "zh" | "en" = "en"): string {
  const minutes = Math.round((item.to - item.from) / 60_000);
  const idle = (span: string) => (locale === "zh" ? `空闲 ${span}` : `${span} idle`);
  if (minutes < 60) return idle(`${minutes}m`);
  const hours = Math.floor(minutes / 60);
  if (hours < 48) return idle(minutes % 60 === 0 ? `${hours}h` : `${hours}h ${minutes % 60}m`);
  return idle(`${Math.round(hours / 24)}d`);
}
