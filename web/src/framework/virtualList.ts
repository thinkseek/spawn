// Pure windowing/layout engine for VirtualViewport (issue #389, zero React/DOM imports).

export const DEFAULT_OVERSCAN = 8;

export interface VirtualRange {
  readonly start: number;
  readonly end: number;
  readonly firstVisible: number;
  readonly lastVisible: number;
  readonly top: number;
  readonly bottom: number;
  readonly totalHeight: number;
  readonly scrollTop: number;
  readonly viewportHeight: number;
}

export interface ScrollAnchor {
  readonly index: number;
  readonly offset: number;
}

export interface KeyAnchor<K> {
  readonly key: K;
  readonly index: number;
  readonly offset: number;
}

function assertPositiveHeight(height: number, index: number): void {
  if (typeof height !== "number" || !Number.isFinite(height) || height <= 0) {
    throw new RangeError(
      `virtualList: row ${index} height must be a positive finite number, got ${String(height)}`,
    );
  }
}

function assertCount(count: number): void {
  if (!Number.isInteger(count) || count < 0)
    throw new RangeError(`virtualList: count must be a non-negative integer, got ${String(count)}`);
}

export class VirtualLayout {
  readonly count: number;
  readonly offsets: Float64Array;
  readonly totalHeight: number;

  private constructor(count: number, offsets: Float64Array) {
    this.count = count;
    this.offsets = offsets;
    this.totalHeight = count === 0 ? 0 : offsets[count];
  }

  static fixed(count: number, rowHeight: number): VirtualLayout {
    assertCount(count);
    assertPositiveHeight(rowHeight, 0);
    const offsets = new Float64Array(count + 1);
    for (let i = 0; i < count; i += 1) offsets[i + 1] = (i + 1) * rowHeight;
    return new VirtualLayout(count, offsets);
  }

  static fromHeights(count: number, heightAt: (index: number) => number): VirtualLayout {
    assertCount(count);
    const offsets = new Float64Array(count + 1);
    let total = 0;
    for (let i = 0; i < count; i += 1) {
      const height = heightAt(i);
      assertPositiveHeight(height, i);
      total += height;
      offsets[i + 1] = total;
    }
    return new VirtualLayout(count, offsets);
  }

  static variable(heights: ArrayLike<number>): VirtualLayout {
    return VirtualLayout.fromHeights(heights.length, (i) => heights[i]);
  }

  heightAt(index: number): number {
    return this.offsets[index + 1] - this.offsets[index];
  }

  offsetAt(index: number): number {
    return this.offsets[index];
  }

  indexAtY(y: number): number {
    const n = this.count;
    if (n === 0) return -1;
    if (y <= 0) return 0;
    if (y >= this.totalHeight) return n - 1;
    let lo = 0;
    let hi = n;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.offsets[mid] <= y) lo = mid + 1;
      else hi = mid;
    }
    return lo - 1;
  }

  range(
    scrollTop: number,
    viewportHeight: number,
    overscan: number = DEFAULT_OVERSCAN,
  ): VirtualRange {
    return computeVirtualRange(this, scrollTop, viewportHeight, overscan);
  }
}

export const clamp = (value: number, min: number, max: number): number =>
  value < min ? min : value > max ? max : value;

export const maxScrollTop = (layout: VirtualLayout, viewportHeight: number): number =>
  Math.max(0, layout.totalHeight - viewportHeight);

export function computeVirtualRange(
  layout: VirtualLayout,
  scrollTop: number,
  viewportHeight: number,
  overscan: number = DEFAULT_OVERSCAN,
): VirtualRange {
  const count = layout.count;
  const vh = Number.isFinite(viewportHeight) && viewportHeight > 0 ? viewportHeight : 0;
  const st = clamp(Number.isFinite(scrollTop) ? scrollTop : 0, 0, maxScrollTop(layout, vh));
  const over = Number.isInteger(overscan) && overscan >= 0 ? overscan : DEFAULT_OVERSCAN;
  if (count === 0) {
    return {
      start: 0,
      end: 0,
      firstVisible: -1,
      lastVisible: -1,
      top: 0,
      bottom: 0,
      totalHeight: 0,
      scrollTop: st,
      viewportHeight: vh,
    };
  }
  const firstVisible = layout.indexAtY(st);
  const lastVisible = layout.indexAtY(st + vh);
  const start = clamp(firstVisible - over, 0, count);
  const end = clamp(lastVisible + 1 + over, 0, count);
  return {
    start,
    end,
    firstVisible,
    lastVisible,
    top: layout.offsets[start],
    bottom: layout.offsets[end],
    totalHeight: layout.totalHeight,
    scrollTop: st,
    viewportHeight: vh,
  };
}

export const isAtBottom = (
  scrollTop: number,
  viewportHeight: number,
  totalHeight: number,
  slack = 0,
): boolean => totalHeight - (scrollTop + viewportHeight) <= slack;

export const bottomScrollTop = maxScrollTop;

export function captureScrollAnchor(
  layout: VirtualLayout,
  scrollTop: number,
): ScrollAnchor | null {
  const index = layout.indexAtY(scrollTop);
  return index < 0 ? null : { index, offset: scrollTop - layout.offsets[index] };
}

export function scrollTopForAnchor(
  layout: VirtualLayout,
  anchor: ScrollAnchor,
  viewportHeight: number,
): number {
  const index = clamp(anchor.index, 0, layout.count - 1);
  return clamp(layout.offsets[index] + anchor.offset, 0, maxScrollTop(layout, viewportHeight));
}

export function captureKeyAnchor<K>(
  keys: readonly K[],
  layout: VirtualLayout,
  scrollTop: number,
): KeyAnchor<K> | null {
  const index = layout.indexAtY(scrollTop);
  return index < 0 || index >= keys.length
    ? null
    : { key: keys[index], index, offset: scrollTop - layout.offsets[index] };
}

export function scrollTopForKeyAnchor<K>(
  keys: readonly K[],
  layout: VirtualLayout,
  anchor: KeyAnchor<K>,
  viewportHeight: number,
): number | null {
  const index = keys.indexOf(anchor.key);
  return index < 0
    ? null
    : clamp(layout.offsets[index] + anchor.offset, 0, maxScrollTop(layout, viewportHeight));
}

export const clampIndex = (index: number, count: number): number =>
  count <= 0 ? -1 : clamp(index, 0, count - 1);

export const moveSelection = (current: number, delta: number, count: number): number =>
  count <= 0 ? -1 : current < 0 ? (delta >= 0 ? 0 : count - 1) : clamp(current + delta, 0, count - 1);

export const moveSelectionPage = (
  current: number,
  direction: 1 | -1,
  pageSize: number,
  count: number,
): number => moveSelection(current, direction * Math.max(1, pageSize - 1), count);

export const selectionRange = (anchor: number, focus: number): { start: number; end: number } => ({
  start: Math.min(anchor, focus),
  end: Math.max(anchor, focus),
});

export function scrollTopForIndex(
  layout: VirtualLayout,
  index: number,
  scrollTop: number,
  viewportHeight: number,
): number | null {
  if (index < 0 || index >= layout.count) return null;
  const top = layout.offsets[index];
  const bottom = layout.offsets[index + 1];
  if (top < scrollTop) return top;
  if (bottom > scrollTop + viewportHeight) return bottom - viewportHeight;
  return null;
}
