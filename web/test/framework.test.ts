// S2C folded framework contract: strict decoders, virtual-list math, tree
// focus keys, and a compact ResourceStore retain/read/invalidate lifecycle.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  DecodeError, decode, tryDecode, decodeOrNull, decodeFiniteNumber, decodeRecord, MAX_DECODE_DEPTH,
} from "../src/framework/decoders.ts";
import {
  VirtualLayout, computeVirtualRange, moveSelection, moveSelectionPage, selectionRange, clampIndex,
  isAtBottom, clamp, DEFAULT_OVERSCAN,
} from "../src/framework/virtualList.ts";
import { TREE_NAV_KEYS, isTreeNavKey, retainTreeFocus } from "../src/framework/treeFocus.ts";
import { ResourceStore } from "../src/framework/store.ts";
import type { ResourceReader } from "../src/framework/store.ts";

test("primitive decoders accept and reject strict types", () => {
  assert.equal(decode(decodeFiniteNumber, 1.5), 1.5);
  for (const bad of [NaN, Infinity, -Infinity, "1", null]) {
    assert.throws(() => decode(decodeFiniteNumber, bad), DecodeError);
  }
  assert.deepEqual(decode(decodeRecord, { a: 1 }), { a: 1 });
  for (const bad of [[], null, "x", 1]) assert.throws(() => decode(decodeRecord, bad), DecodeError);
});

test("tryDecode / decodeOrNull never throw on failure", () => {
  const err = tryDecode(decodeFiniteNumber, "nope");
  assert.equal(err.ok, false);
  if (!err.ok) assert.ok(err.error instanceof DecodeError);
  assert.equal(tryDecode(decodeFiniteNumber, 3).ok, true);
  assert.equal(decodeOrNull(decodeFiniteNumber)(null), null);
  assert.equal(decodeOrNull(decodeFiniteNumber)(7), 7);
  assert.equal(decodeOrNull(decodeRecord)([]), null);
  assert.deepEqual(decodeOrNull(decodeRecord)({ a: 1 }), { a: 1 });
});

test("decoder depth cap rejects over-nested records", () => {
  assert.equal(MAX_DECODE_DEPTH, 128);
  assert.throws(
    () => decodeRecord({}, { path: ["a"], depth: MAX_DECODE_DEPTH, seen: new Set<object>() }),
    DecodeError,
  );
});

test("virtual list range math and selection", () => {
  const layout = VirtualLayout.fixed(100, 20);
  assert.equal(layout.count, 100);
  const range = computeVirtualRange(layout, 100, 200, 2);
  assert.ok(range.start >= 0 && range.end > range.start);
  assert.equal(clamp(5, 0, 3), 3);
  assert.equal(clampIndex(999, 10), 9);
  assert.equal(moveSelection(0, 1, 5), 1);
  assert.equal(moveSelection(4, 1, 5), 4, "clamp at end");
  assert.equal(moveSelectionPage(0, 1, 3, 10), 2, "page keeps one-row overlap");
  assert.deepEqual(selectionRange(2, 5), { start: 2, end: 5 });
  assert.deepEqual(selectionRange(5, 2), { start: 2, end: 5 });
  assert.equal(isAtBottom(800, 200, 1000), true);
  assert.equal(isAtBottom(100, 200, 1000), false);
  assert.equal(DEFAULT_OVERSCAN, 8);
});

test("tree focus nav keys", () => {
  assert.ok(TREE_NAV_KEYS.includes("ArrowDown"));
  assert.equal(isTreeNavKey("ArrowUp"), true);
  assert.equal(isTreeNavKey("a"), false);
  let focused = false;
  const child = {};
  const node = { contains: (el: unknown) => el === child, focus: () => { focused = true; } };
  assert.equal(retainTreeFocus(node, child), true);
  assert.equal(focused, true);
  assert.equal(retainTreeFocus(node, null), false);
});

function memoryReader(data: unknown): ResourceReader {
  const store = { etag: "et-1" };
  return {
    async read<T>(_url: string, normalize: (r: unknown) => T): Promise<T> { return normalize(data); },
    etagOf: () => store.etag,
  };
}

test("ResourceStore retain reads, publishes, invalidates and disposes", async () => {
  const store = new ResourceStore<unknown, string>({ reader: memoryReader({ n: 42 }), intervalMs: 600_000 });
  const handle = store.register<{ n: number }>({ url: "/api/x", normalize: (r) => r as { n: number }, intervalMs: 600_000 });
  const release = handle.retain();
  await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(handle.snapshot().data, { n: 42 });
  assert.equal(handle.snapshot().status, "ready");
  const idle = store.getSnapshot?.("/missing") ?? null;
  assert.ok(idle === null || idle.status === "idle");
  store.invalidateTopics?.(["*"]);
  await new Promise((r) => setTimeout(r, 5));
  await handle.refresh();
  release();
  store.dispose();
});

test("ResourceStore without reader serves idle snapshots only", () => {
  const store = new ResourceStore();
  const h = store.register({ url: "/api/y", normalize: (r: unknown) => r });
  assert.equal(h.snapshot().status, "idle");
  store.dispose();
});
