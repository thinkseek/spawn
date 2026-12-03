import assert from "node:assert/strict";
import { test } from "node:test";
import { performance } from "node:perf_hooks";

import {
  VirtualLayout,
  DEFAULT_OVERSCAN,
  clamp,
  computeVirtualRange,
  isAtBottom,
  bottomScrollTop,
  captureScrollAnchor,
  scrollTopForAnchor,
  captureKeyAnchor,
  scrollTopForKeyAnchor,
  clampIndex,
  moveSelection,
  moveSelectionPage,
  selectionRange,
  scrollTopForIndex,
  maxScrollTop,
} from "../src/framework/virtualList.ts";

/** Deterministic PRNG so the 100k benchmark is reproducible. */
function mulberry32(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4_294_967_296;
  };
}

test("fixed layout: offsets, hit testing and the window with overscan", () => {
  const layout = VirtualLayout.fixed(1000, 28);
  assert.equal(layout.count, 1000);
  assert.equal(layout.totalHeight, 28_000);
  assert.equal(layout.offsets.length, 1001);
  assert.equal(layout.offsetAt(0), 0);
  assert.equal(layout.offsetAt(999), 999 * 28);
  assert.equal(layout.heightAt(42), 28);

  assert.equal(layout.indexAtY(0), 0);
  assert.equal(layout.indexAtY(27), 0);
  assert.equal(layout.indexAtY(28), 1); // exactly on the boundary starts row 1
  assert.equal(layout.indexAtY(588), 21);
  assert.equal(layout.indexAtY(28_000), 999); // bottom clamps to last row
  assert.equal(layout.indexAtY(-50), 0);

  const top = computeVirtualRange(layout, 0, 600, 8);
  assert.equal(top.firstVisible, 0);
  assert.equal(top.lastVisible, 21);
  assert.equal(top.start, 0); // overscan clamped at the top
  assert.equal(top.end, 30); // 21 + 1 + 8
  assert.equal(top.top, 0);
  assert.equal(top.bottom, 30 * 28);

  const bottom = computeVirtualRange(layout, 27_400, 600, 8);
  assert.equal(bottom.firstVisible, 978);
  assert.equal(bottom.lastVisible, 999);
  assert.equal(bottom.start, 970);
  assert.equal(bottom.end, 1000); // overscan clamped at the end

  // Default overscan constant is positive and the method matches the fn.
  assert.equal(layout.range(1000, 600).start, computeVirtualRange(layout, 1000, 600).start);
  assert.ok(DEFAULT_OVERSCAN > 0);
});

test("variable layout: prefix sums and O(log N) hit testing match a linear scan", () => {
  const heights = [40, 24, 34, 28, 40, 24, 34, 28, 12, 60];
  const layout = VirtualLayout.variable(heights);
  const expectedOffsets = [0];
  let sum = 0;
  for (const h of heights) {
    sum += h;
    expectedOffsets.push(sum);
  }
  assert.equal(layout.totalHeight, sum);
  for (let i = 0; i <= heights.length; i += 1) {
    assert.ok(Math.abs(layout.offsets[i] - expectedOffsets[i]) < 1e-9);
  }
  assert.equal(layout.heightAt(3), 28);

  const bruteIndexAtY = (y: number): number => {
    if (y <= 0) return 0;
    if (y >= layout.totalHeight) return layout.count - 1;
    for (let i = 0; i < layout.count; i += 1) {
      if (y >= layout.offsets[i] && y < layout.offsets[i + 1]) return i;
    }
    return layout.count - 1;
  };
  const samples = [0, 1, 39, 40, 63, 64, 88, 116, 128, 140, 152, 164, 176, 188, 200, 212, 224, 236, 248, sum - 1, sum];
  for (const y of samples) assert.equal(layout.indexAtY(y), bruteIndexAtY(y), `indexAtY(${y})`);
});

test("computeVirtualRange always contains every intersecting row", () => {
  const rng = mulberry32(1234);
  const heights = Array.from({ length: 500 }, () => 20 + Math.floor(rng() * 100));
  const layout = VirtualLayout.variable(heights);
  const viewport = 700;
  for (let scrollTop = 0; scrollTop <= layout.totalHeight; scrollTop += 337) {
    const range = computeVirtualRange(layout, scrollTop, viewport, 6);
    // Brute force the strictly visible rows.
    const visible: number[] = [];
    for (let i = 0; i < layout.count; i += 1) {
      const top = layout.offsets[i];
      const bottom = layout.offsets[i + 1];
      if (bottom > scrollTop && top < scrollTop + viewport) visible.push(i);
    }
    assert.ok(visible.length > 0 || layout.count === 0);
    assert.ok(range.start <= visible[0], `start ${range.start} <= first visible ${visible[0]} at ${scrollTop}`);
    assert.ok(range.end > visible[visible.length - 1], `end ${range.end} > last visible ${visible.at(-1)} at ${scrollTop}`);
    // The window never exceeds the model.
    assert.ok(range.start >= 0 && range.end <= layout.count);
    // Overscan is bounded by the requested rows.
    assert.ok(range.start >= range.firstVisible - 6);
    assert.ok(range.end <= range.lastVisible + 1 + 6);
  }
});

test("layout rejects non-positive heights and bad counts", () => {
  assert.throws(() => VirtualLayout.fixed(10, 0), /positive finite/);
  assert.throws(() => VirtualLayout.fixed(-1, 28), /non-negative integer/);
  assert.throws(() => VirtualLayout.variable([28, 0, 28]), /positive finite/);
  assert.throws(() => VirtualLayout.variable([28, Number.NaN]), /positive finite/);
  assert.throws(() => VirtualLayout.fromHeights(3, () => -5), /positive finite/);
});

test("keyed anchors survive a prepend and an expansion", () => {
  const oldHeights = Array.from({ length: 1000 }, (_, i) => 40 + (i % 5) * 10); // 40..80
  const oldKeys = oldHeights.map((_, i) => `row-${i}`);
  const oldLayout = VirtualLayout.variable(oldHeights);
  const viewport = 800;

  // Anchor on the row at content y 12_345.
  const anchor = captureKeyAnchor(oldKeys, oldLayout, 12_345)!;
  assert.ok(anchor);
  const anchoredOldTop = oldLayout.offsetAt(anchor.index);
  assert.ok(12_345 >= anchoredOldTop && 12_345 < anchoredOldTop + oldLayout.heightAt(anchor.index));

  // Prepend ten 30 px rows (new events / a loaded earlier page).
  const prependH = 10 * 30;
  const newHeights = [...Array<number>(10).fill(30), ...oldHeights];
  const newKeys = [...Array.from({ length: 10 }, (_, i) => `pre-${i}`), ...oldKeys];
  const newLayout = VirtualLayout.variable(newHeights);
  const restored = scrollTopForKeyAnchor(newKeys, newLayout, anchor, viewport);
  assert.equal(restored, 12_345 + prependH);
  // The same key is now 300 px lower and the anchor offset is preserved.
  const newIndex = newKeys.indexOf(anchor.key);
  assert.equal(newLayout.offsetAt(newIndex) + anchor.offset, restored);

  // An expansion of an earlier row shifts everything below it by the delta.
  // Heights cycle 40,50,60,70,80 per five rows (300 px per block), so
  // offsets[35] === 2100 and offsets[50] === 3000; row 50 itself is 40 px.
  const expandHeights = oldHeights.slice();
  expandHeights[50] = 300; // row 50 grows 40 → 300 (+260)
  const expandLayout = VirtualLayout.variable(expandHeights);
  const expandedDelta = expandLayout.heightAt(50) - oldLayout.heightAt(50);
  assert.equal(expandedDelta, 260);

  // Anchor above the expanded row: its position is unchanged.
  const aboveAnchor = captureKeyAnchor(oldKeys, oldLayout, 2_100)!;
  assert.equal(aboveAnchor.index, 35);
  assert.equal(scrollTopForKeyAnchor(oldKeys, expandLayout, aboveAnchor, viewport), 2_100);

  // Anchor below the expanded row (y=3200 → row 53 spans [3150,3220),
  // offset 50 inside it): the whole anchor shifts down by the expansion delta.
  const belowAnchor = captureKeyAnchor(oldKeys, oldLayout, 3_200)!;
  assert.equal(belowAnchor.index, 53);
  assert.equal(belowAnchor.offset, 50);
  assert.equal(scrollTopForKeyAnchor(oldKeys, expandLayout, belowAnchor, viewport), 3_200 + 260);

  // A key that disappeared (filter) reports null instead of guessing.
  assert.equal(scrollTopForKeyAnchor(["other"], VirtualLayout.fixed(1, 28), anchor, viewport), null);

  // Index anchors clamp to the scroll extent.
  const indexAnchor = captureScrollAnchor(oldLayout, 999_999)!;
  const restoredIndex = scrollTopForAnchor(oldLayout, indexAnchor, viewport);
  assert.equal(restoredIndex, maxScrollTop(oldLayout, viewport));
});

test("stick-to-bottom and scroll-into-view helpers", () => {
  const layout = VirtualLayout.fixed(100, 28); // total 2800
  assert.equal(bottomScrollTop(layout, 600), 2200);
  assert.equal(isAtBottom(2200, 600, 2800, 56), true);
  assert.equal(isAtBottom(2100, 600, 2800, 56), false);
  assert.equal(isAtBottom(2160, 600, 2800, 56), true); // 2800 - 2760 = 40 <= 56

  // scrollTopForIndex mirrors the views' scrollRowIntoView semantics.
  assert.equal(scrollTopForIndex(layout, 10, 1000, 600), 280); // row above → align top
  assert.equal(scrollTopForIndex(layout, 60, 1000, 600), 1708 - 600); // below → align bottom
  assert.equal(scrollTopForIndex(layout, 40, 1000, 600), null); // fully visible
  assert.equal(scrollTopForIndex(layout, 99, 0, 600), 2800 - 600); // last row below → pin bottom
  assert.equal(scrollTopForIndex(layout, 500, 0, 600), null); // out of range index
});

test("keyboard selection and range helpers", () => {
  // clampIndex is a plain range clamp; the "-1 = no selection" convention
  // lives in moveSelection.
  assert.equal(clampIndex(-1, 10), 0);
  assert.equal(clampIndex(12, 10), 9);
  assert.equal(clampIndex(3, 0), -1); // empty model keeps the no-selection sentinel
  assert.equal(moveSelection(-1, 1, 10), 0); // no selection + down → first
  assert.equal(moveSelection(-1, -1, 10), 9); // no selection + up → last
  assert.equal(moveSelection(4, 1, 10), 5);
  assert.equal(moveSelection(9, 1, 10), 9); // clamp at end
  assert.equal(moveSelection(0, -1, 10), 0); // clamp at start
  assert.equal(moveSelectionPage(0, 1, 10, 100), 9); // page size 10 → move 9
  assert.deepEqual(selectionRange(7, 2), { start: 2, end: 7 });
  assert.deepEqual(selectionRange(2, 7), { start: 2, end: 7 });
  assert.equal(clamp(42, 0, 10), 10);
});

test("BENCHMARK: 100,000 variable-height rows compute a frame window in <2 ms", () => {
  const COUNT = 100_000;
  const rng = mulberry32(0x389);
  const heights = new Float64Array(COUNT);
  for (let i = 0; i < COUNT; i += 1) heights[i] = 20 + Math.floor(rng() * 110); // 20..129

  const buildStart = performance.now();
  const layout = VirtualLayout.variable(heights);
  const buildMs = performance.now() - buildStart;

  assert.equal(layout.count, COUNT);
  assert.equal(layout.offsets.length, COUNT + 1);
  assert.ok(layout.totalHeight > COUNT * 20);
  assert.ok(layout.totalHeight < COUNT * 130);

  // Correctness: binary hit testing against an independent linear prefix
  // check at deterministic positions across the whole axis.
  const checkPositions = [0, 1, 123_456, 1_000_000, 5_000_000, layout.totalHeight - 1, layout.totalHeight];
  for (const y of checkPositions) {
    const index = layout.indexAtY(y);
    assert.ok(index >= 0 && index < COUNT);
    assert.ok(layout.offsets[index] <= y);
    if (index + 1 < layout.offsets.length) assert.ok(y < layout.offsets[index + 1] || y >= layout.totalHeight);
  }

  const viewport = 900;
  const maxScroll = maxScrollTop(layout, viewport);
  const FRAMES = 500;
  const durations: number[] = [];
  let checksum = 0;
  for (let frame = 0; frame < FRAMES; frame += 1) {
    const scrollTop = (frame * 7919) % maxScroll; // deterministic sweep
    const start = performance.now();
    const range = layout.range(scrollTop, viewport, 8);
    durations.push(performance.now() - start);
    checksum += range.end - range.start;
    // Every frame must window a sane, small set of rows.
    assert.ok(range.end > range.start);
    assert.ok(range.end - range.start < 200, `window too large: ${range.end - range.start}`);
  }
  durations.sort((a, b) => a - b);
  const median = durations[Math.floor(FRAMES / 2)];
  const p95 = durations[Math.floor(FRAMES * 0.95)];
  const p99 = durations[Math.floor(FRAMES * 0.99)];
  const max = durations[FRAMES - 1];
  console.log(
    `[virtualList benchmark] rows=${COUNT} build=${buildMs.toFixed(3)}ms ` +
      `frames=${FRAMES} median=${median.toFixed(4)}ms p95=${p95.toFixed(4)}ms ` +
      `p99=${p99.toFixed(4)}ms max=${max.toFixed(4)}ms checksum=${checksum}`,
  );
  // The frame budget is 2 ms; the binary-search window is O(log N) and the
  // measured p95 is orders of magnitude below it on the verification host.
  assert.ok(median < 0.5, `median frame ${median}ms too slow`);
  assert.ok(p95 < 2, `p95 frame ${p95}ms exceeds the 2ms budget`);
  assert.ok(max < 20, `worst frame ${max}ms unexpectedly slow`);
});
