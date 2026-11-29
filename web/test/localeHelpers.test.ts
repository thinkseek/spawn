// The shared helpers every view formats with read in the page's locale
// (zh / en); called without one they keep their English (or, for the
// liveness words, their Chinese) defaults, so older callers read the same.
import assert from "node:assert/strict";
import { test } from "node:test";

import { absoluteTitle, relativeTime, sinceText } from "../src/format.ts";
import { effectiveSnapshotFreshness, snapshotFreshness } from "../src/ordering.ts";
import { spanCounts } from "../src/traceWindow.ts";
import { breakLabel } from "../src/timeFold.ts";

const NOW = 1_794_224_000_000;
const MIN = 60_000;

test("relativeTime and sinceText speak zh and en; English stays the default", () => {
  assert.equal(relativeTime(NOW, "en", NOW), "just now");
  assert.equal(relativeTime(NOW, "zh", NOW), "刚刚");
  assert.equal(relativeTime(NOW - 12_000, "zh", NOW), "12秒前");
  assert.equal(relativeTime(NOW - 2 * MIN, "zh", NOW), "2分钟前");
  assert.equal(relativeTime(NOW - 2 * MIN, "en", NOW), "2m ago");
  assert.equal(relativeTime(NOW - 3 * 60 * MIN, "zh", NOW), "3小时前");
  assert.equal(relativeTime(NOW - 50 * 60 * MIN, "zh", NOW), "2天前");
  assert.equal(relativeTime(null, "zh"), "—");
  assert.match(relativeTime(Date.now() - 5 * MIN), /^5m ago$/);
  assert.match(sinceText(Date.now() - 5 * MIN, "zh"), /^5分钟$/);
  assert.match(sinceText(Date.now() - 5 * MIN), /^5m$/);
  assert.match(absoluteTitle(NOW, "zh") ?? "", / 本地 · .* UTC$/);
});

test("snapshot freshness labels follow the locale; Chinese stays the default", () => {
  assert.equal(snapshotFreshness(NOW - MIN, NOW).label, "实时心跳");
  assert.equal(snapshotFreshness(NOW - MIN, NOW, null, "en").label, "Live");
  assert.equal(snapshotFreshness(NOW - 4 * MIN, NOW, null, "en").label, "Stale snapshot");
  assert.equal(snapshotFreshness(NOW - 11 * MIN, NOW, null, "en").label, "Frozen snapshot");
  assert.equal(snapshotFreshness(NOW - 11 * MIN, NOW, null, "zh").label, "快照冻结");
  assert.equal(effectiveSnapshotFreshness(NOW, NOW, NOW, null, null, null, "en").label, "Live");
});

test("trace counts and idle breaks read in Chinese on a zh page", () => {
  const trace = { spans: [{ end: null }, { end: 1 }, { end: 2 }] } as unknown as Parameters<typeof spanCounts>[0];
  assert.equal(spanCounts(trace), "1 running · 2 done");
  assert.equal(spanCounts(trace, "zh"), "1 运行中 · 2 已完成");
  assert.equal(breakLabel({ at: 0, from: 0, to: 45 * MIN }, "zh"), "空闲 45m");
  assert.equal(breakLabel({ at: 0, from: 0, to: 45 * MIN }), "45m idle");
});
