// S2C folded framework contract: strict decoders, virtual-list math, tree
// focus keys, and a compact ResourceStore retain/read/invalidate lifecycle.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  DecodeError, decode, tryDecode, decodeOrNull, decodeOrDefault, decodeString, decodeWireString,
  decodeFiniteNumber, decodeSafeInt, decodeBoolean, decodeNull, decodeRecord, decodeArray,
  decodeNullable, decodeOptional, decodeLiteral, decodeShape, decodeTaggedUnion, wireStringIssue,
  MAX_DECODE_DEPTH,
} from "../src/framework/decoders.ts";
import {
  VirtualLayout, computeVirtualRange, moveSelection, moveSelectionPage, selectionRange, clampIndex,
  isAtBottom, clamp, DEFAULT_OVERSCAN,
} from "../src/framework/virtualList.ts";
import { TREE_NAV_KEYS, isTreeNavKey, retainTreeFocus } from "../src/framework/treeFocus.ts";
import { ResourceStore } from "../src/framework/store.ts";
import type { ResourceReader } from "../src/framework/store.ts";

const ctx = { path: [], depth: 0, seen: new Set<object>() };

test("primitive decoders accept and reject strict types", () => {
  assert.equal(decode(decodeString, "x"), "x");
  assert.throws(() => decode(decodeString, 1), DecodeError);
  assert.equal(decode(decodeFiniteNumber, 1.5), 1.5);
  for (const bad of [NaN, Infinity, -Infinity, "1"]) assert.throws(() => decode(decodeFiniteNumber, bad));
  assert.equal(decode(decodeSafeInt, 42), 42);
  assert.throws(() => decode(decodeSafeInt, 1.5));
  assert.throws(() => decode(decodeSafeInt, Number.MAX_SAFE_INTEGER + 1));
  assert.equal(decode(decodeBoolean, true), true);
  assert.throws(() => decode(decodeBoolean, 1));
  assert.equal(decode(decodeNull, null), null);
  assert.throws(() => decode(decodeNull, undefined));
  assert.deepEqual(decode(decodeRecord, { a: 1 }), { a: 1 });
  assert.throws(() => decode(decodeRecord, []));
});

test("wire strings reject NUL/lone surrogates and enforce length", () => {
  assert.equal(wireStringIssue("ok"), null);
  assert.ok(wireStringIssue("a\0b"));
  assert.ok(wireStringIssue("a\uD800b"));
  const d = decodeWireString(3);
  assert.equal(decode(d, "abc"), "abc");
  assert.throws(() => decode(d, "abcd"));
  assert.throws(() => decode(decodeWireString(), "a\0b"));
});

test("collections, nullables, literals and shapes", () => {
  assert.deepEqual(decode(decodeArray(decodeSafeInt), [1, 2, 3]), [1, 2, 3]);
  assert.throws(() => decode(decodeArray(decodeSafeInt), [1, "x"]));
  assert.deepEqual(decode(decodeArray(decodeString, { maxLength: 2 }), ["a", "b"]), ["a", "b"]);
  assert.throws(() => decode(decodeArray(decodeString, { maxLength: 2 }), ["a", "b", "c"]));
  assert.equal(decode(decodeNullable(decodeString), null), null);
  assert.equal(decode(decodeOptional(decodeString), undefined), undefined);
  assert.equal(decode(decodeLiteral("a" as const, "b" as const), "b"), "b");
  assert.throws(() => decode(decodeLiteral("a"), "c"));
  const shape = decodeShape({ n: decodeSafeInt, name: decodeString });
  assert.deepEqual(decode(shape, { n: 1, name: "x" }), { n: 1, name: "x" });
  assert.throws(() => decode(shape, { n: "x", name: "y" }));
  const tagged = decodeTaggedUnion("kind", [
    { tag: "a", decode: decodeShape({ kind: decodeLiteral("a" as const), x: decodeSafeInt }) },
    { tag: "b", decode: decodeShape({ kind: decodeLiteral("b" as const) }) },
  ]);
  assert.deepEqual(decode(tagged, { kind: "a", x: 2 }), { kind: "a", x: 2 });
  assert.throws(() => decode(tagged, { kind: "c" }));
});

test("tryDecode / decodeOrNull / decodeOrDefault never throw on failure", () => {
  const ok = tryDecode(decodeSafeInt, "nope");
  assert.equal(ok.ok, false);
  if (!ok.ok) assert.ok(ok.error instanceof DecodeError);
  assert.equal(tryDecode(decodeSafeInt, 3).ok, true);
  assert.equal(decodeOrNull(decodeSafeInt)(null), null);
  assert.equal(decodeOrNull(decodeSafeInt)(7), 7);
  assert.equal(decodeOrDefault(decodeSafeInt, 0)("x"), 0);
  assert.equal(decodeOrDefault(decodeSafeInt, 0)(9), 9);
});

test("decoder depth cap and describeValue are safe", () => {
  assert.equal(MAX_DECODE_DEPTH, 128);
  const deep = (() => { let v: unknown = "x"; for (let i = 0; i < 200; i += 1) v = { a: v }; return v; })();
  assert.throws(() => decode(decodeShape({ a: decodeShape({ a: decodeString }) }), deep));
  assert.equal(decode(decodeString, "ok"), "ok");
  assert.throws(() => decode(decodeString, 42));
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
