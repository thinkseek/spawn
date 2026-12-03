// Pure windowing/layout engine for the framework's virtual viewport (issue
// #389). It owns only geometry: a prefix-sum offset index over row heights,
// O(log N) hit testing, the visible window with overscan, scroll anchors
// that survive prepends/expansions, stick-to-bottom and keyboard selection
// helpers. It imports no React and no DOM, so a 100,000-row layout is
// benchmarked under `node --test`.
//
// Coordinate convention: row `i` occupies content y in
// `[offsets[i], offsets[i] + heights[i])`; `offsets` has `count + 1` entries
// and `offsets[count] === totalHeight`. All heights are positive finite
// numbers so the offset array is strictly increasing and binary search is
// unambiguous.

/** Rows rendered beyond the strictly visible ones on each side. */
export const DEFAULT_OVERSCAN = 8;

/** A window of rows to render. `[start, end)` are row indices; the range is
 * expressed in the same content coordinates as the layout. */
export interface VirtualRange {
  /** First row index to render (inclusive), already including overscan. */
  readonly start: number;
  /** One past the last row index to render (exclusive). */
  readonly end: number;
  /** First row intersecting the top edge (before overscan). */
  readonly firstVisible: number;
  /** Last row intersecting the bottom edge (inclusive, before overscan). */
  readonly lastVisible: number;
  /** Content y of `start`. */
  readonly top: number;
  /** Content y of `end` (== offset of the first unrendered row). */
  readonly bottom: number;
  readonly totalHeight: number;
  readonly scrollTop: number;
  readonly viewportHeight: number;
}

/** A captured scroll position anchored to the row at the top edge. */
export interface ScrollAnchor {
  readonly index: number;
  /** Distance from the anchored row's top to the scroll position. */
  readonly offset: number;
}

/** A scroll anchor identified by a stable row key, so it survives
 * prepends, inserts and height changes that rebuild the index. */
export interface KeyAnchor<K> {
  readonly key: K;
  /** Row index in the layout the anchor was captured from. */
  readonly index: number;
  /** Distance from that row's top to the scroll position. */
  readonly offset: number;
}

function assertPositiveHeight(height: number, index: number): void {
  if (typeof height !== "number" || !Number.isFinite(height) || height <= 0) {
    throw new RangeError(`virtualList: row ${index} height must be a positive finite number, got ${String(height)}`);
  }
}

/** Prefix-sum offset index for fixed or variable row heights. */
export class VirtualLayout {
  readonly count: number;
  /** `offsets[i]` is the y of row `i`; length `count + 1`. */
  readonly offsets: Float64Array;
  readonly totalHeight: number;

  private constructor(count: number, offsets: Float64Array) {
    this.count = count;
    this.offsets = offsets;
    this.totalHeight = count === 0 ? 0 : offsets[count];
  }

  /** Every row has the same height (the TraceView case: 28 px). */
  static fixed(count: number, rowHeight: number): VirtualLayout {
    if (!Number.isInteger(count) || count < 0) {
      throw new RangeError(`virtualList: count must be a non-negative integer, got ${String(count)}`);
    }
    assertPositiveHeight(rowHeight, 0);
    const offsets = new Float64Array(count + 1);
    for (let i = 0; i < count; i += 1) offsets[i + 1] = (i + 1) * rowHeight;
    return new VirtualLayout(count, offsets);
  }

  /** Variable heights given as an array-like (a `number[]`, `Float64Array`,
   * or the `h` fields of a model's rows). */
  static variable(heights: ArrayLike<number>): VirtualLayout {
    const count = heights.length;
    const offsets = new Float64Array(count + 1);
    let total = 0;
    for (let i = 0; i < count; i += 1) {
      const height = heights[i];
      assertPositiveHeight(height, i);
      total += height;
      offsets[i + 1] = total;
    }
    return new VirtualLayout(count, offsets);
  }

  /** Variable heights produced by a provider (avoids building a heights
   * array when the caller already owns per-row geometry). */
  static fromHeights(count: number, heightAt: (index: number) => number): VirtualLayout {
    if (!Number.isInteger(count) || count < 0) {
      throw new RangeError(`virtualList: count must be a non-negative integer, got ${String(count)}`);
    }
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

  /** Height of row `index`. */
  heightAt(index: number): number {
    return this.offsets[index + 1] - this.offsets[index];
  }

  /** Y of the top edge of row `index` (no clamping; callers pass valid
   * indices from range/key helpers). */
  offsetAt(index: number): number {
    return this.offsets[index];
  }

  /** The row whose interval contains content y `y`; boundary y exactly at
   * an offset returns the row starting there. Out-of-range y clamps to the
   * first/last row. Returns `-1` for an empty layout. O(log N). */
  indexAtY(y: number): number {
    const n = this.count;
    if (n === 0) return -1;
    if (y <= 0) return 0;
    if (y >= this.totalHeight) return n - 1;
    // Largest i with offsets[i] <= y, searched over offsets[0..n].
    let lo = 0;
    let hi = n;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (this.offsets[mid] <= y) lo = mid + 1;
      else hi = mid;
    }
    return lo - 1;
  }

  /** The render window for a scroll position and viewport height. */
  range(scrollTop: number, viewportHeight: number, overscan: number = DEFAULT_OVERSCAN): VirtualRange {
    return computeVirtualRange(this, scrollTop, viewportHeight, overscan);
  }
}

/** Clamp `value` into `[min, max]`. */
export function clamp(value: number, min: number, max: number): number {
  if (value < min) return min;
  if (value > max) return max;
  return value;
}

/** Maximum scroll offset for a layout and viewport. */
export function maxScrollTop(layout: VirtualLayout, viewportHeight: number): number {
  return Math.max(0, layout.totalHeight - viewportHeight);
}

/** Compute the windowed row range for `scrollTop`/`viewportHeight`. The
 * scroll position is clamped to the valid scroll extent so a transient
 * zero-height viewport or a just-shrunk layout cannot produce a bad window. */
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
  // Include the row at the bottom edge (its top may equal the edge); the
  // overscan extension then covers the rows just beyond.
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

/** Whether the scroll position is within `slack` px of the bottom (the
 * TraceView/EventList stick test uses 56 px). */
export function isAtBottom(
  scrollTop: number,
  viewportHeight: number,
  totalHeight: number,
  slack: number = 0,
): boolean {
  return totalHeight - (scrollTop + viewportHeight) <= slack;
}

/** Scroll top that pins the bottom of the content to the viewport bottom. */
export function bottomScrollTop(layout: VirtualLayout, viewportHeight: number): number {
  return maxScrollTop(layout, viewportHeight);
}

/** Capture the anchor row at the top edge of the viewport. */
export function captureScrollAnchor(layout: VirtualLayout, scrollTop: number): ScrollAnchor | null {
  const index = layout.indexAtY(scrollTop);
  if (index < 0) return null;
  return { index, offset: scrollTop - layout.offsets[index] };
}

/** Restore a captured index anchor in (possibly rebuilt) layout. */
export function scrollTopForAnchor(
  layout: VirtualLayout,
  anchor: ScrollAnchor,
  viewportHeight: number,
): number {
  const index = clamp(anchor.index, 0, layout.count - 1);
  const top = layout.offsets[index] + anchor.offset;
  return clamp(top, 0, maxScrollTop(layout, viewportHeight));
}

/** Capture a keyed anchor: the row at the top edge plus its stable key. */
export function captureKeyAnchor<K>(
  keys: readonly K[],
  layout: VirtualLayout,
  scrollTop: number,
): KeyAnchor<K> | null {
  const index = layout.indexAtY(scrollTop);
  if (index < 0 || index >= keys.length) return null;
  return { key: keys[index], index, offset: scrollTop - layout.offsets[index] };
}

/** Restore a keyed anchor after the key list/layout changed (prepend,
 * expansion, filter). Returns `null` when the anchored key disappeared; the
 * caller then keeps the current scroll position or falls back to an index
 * anchor. */
export function scrollTopForKeyAnchor<K>(
  keys: readonly K[],
  layout: VirtualLayout,
  anchor: KeyAnchor<K>,
  viewportHeight: number,
): number | null {
  const index = keys.indexOf(anchor.key);
  if (index < 0) return null;
  const top = layout.offsets[index] + anchor.offset;
  return clamp(top, 0, maxScrollTop(layout, viewportHeight));
}

/** Clamp a selection index into `[0, count - 1]`; `-1` means no selection
 * and stays `-1` when `count === 0`. */
export function clampIndex(index: number, count: number): number {
  if (count <= 0) return -1;
  return clamp(index, 0, count - 1);
}

/** Move a selection by `delta` rows (ArrowUp/Down); a current index of `-1`
 * (nothing selected) moves to the first row for a positive delta and the
 * last row for a negative one, matching the views' keyboard behavior. */
export function moveSelection(current: number, delta: number, count: number): number {
  if (count <= 0) return -1;
  if (current < 0) return delta >= 0 ? 0 : count - 1;
  return clamp(current + delta, 0, count - 1);
}

/** Move by a page (PageUp/PageDown), keeping a one-row overlap convention. */
export function moveSelectionPage(current: number, direction: 1 | -1, pageSize: number, count: number): number {
  const step = Math.max(1, pageSize - 1);
  return moveSelection(current, direction * step, count);
}

/** Inclusive ordered range between an anchor and a focus (shift-click /
 * shift-arrows). */
export function selectionRange(anchor: number, focus: number): { start: number; end: number } {
  return { start: Math.min(anchor, focus), end: Math.max(anchor, focus) };
}

/** The scroll top that makes `index` visible with the existing
 * `scrollIntoView` semantics (align top when above, bottom when below), or
 * `null` when it is already fully visible. */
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
