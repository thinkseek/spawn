// Compatibility entrypoint for docs/ui-blueprint.md; folded lifecycle now
// lives in ./framework.test.ts. Core store contract smoke.
import assert from "node:assert/strict";
import { test } from "node:test";
import { MAX_MISSING_SNAPSHOTS, ResourceStore } from "../src/framework/store.ts";

test("frameworkStore entrypoint serves an idle snapshot without a reader", () => {
  const store = new ResourceStore();
  const handle = store.register({ url: "/api/x", normalize: (r: unknown) => r });
  assert.equal(handle.snapshot().status, "idle");
  store.dispose();
});

test("ResourceStore bounds missing snapshots and clears them on reset and dispose", () => {
  const store = new ResourceStore(), first = store.getSnapshot("/api/missing-first");
  for (let i = 0; i < MAX_MISSING_SNAPSHOTS; i += 1) store.getSnapshot(`/api/missing-${i}`);
  assert.notEqual(store.getSnapshot("/api/missing-first"), first, "oldest missing snapshot is evicted");
  const miss = store.getSnapshot("/api/after-reset");
  store.resetData();
  assert.notEqual(store.getSnapshot("/api/after-reset"), miss, "resetData clears missing snapshots");
  const beforeDispose = store.getSnapshot("/api/after-dispose");
  store.dispose();
  assert.notEqual(store.getSnapshot("/api/after-dispose"), beforeDispose, "dispose clears missing snapshots");
});


test("ResourceStore keeps listener-backed missing snapshots stable and notifies on reset/dispose", () => {
  const store = new ResourceStore();
  let resetCalls = 0;
  const unsub = store.subscribe(() => { resetCalls += 1; }, "/api/live-missing");
  const live = store.getSnapshot("/api/live-missing");
  for (let i = 0; i < MAX_MISSING_SNAPSHOTS; i += 1) store.getSnapshot(`/api/fill-${i}`);
  assert.equal(store.getSnapshot("/api/live-missing"), live, "active listener snapshot survives eviction pressure");
  store.resetData();
  assert.equal(resetCalls, 1, "resetData notifies missing-url subscribers");
  assert.notEqual(store.getSnapshot("/api/live-missing"), live);
  unsub();
  let disposeCalls = 0;
  const unsubDispose = store.subscribe(() => { disposeCalls += 1; }, "/api/dispose-missing");
  const beforeDispose = store.getSnapshot("/api/dispose-missing");
  store.dispose();
  assert.equal(disposeCalls, 1, "dispose notifies missing-url subscribers");
  assert.notEqual(store.getSnapshot("/api/dispose-missing"), beforeDispose);
  unsubDispose();
});

test("ResourceStore evicts the oldest missing snapshot even when every key has a listener", () => {
  const store = new ResourceStore();
  const unsubs: Array<() => void> = [];
  const snaps: unknown[] = [];
  for (let i = 0; i < MAX_MISSING_SNAPSHOTS; i += 1) {
    const url = `/api/listened-${i}`;
    unsubs.push(store.subscribe(() => {}, url));
    snaps.push(store.getSnapshot(url));
  }
  store.getSnapshot("/api/listened-overflow");
  assert.equal(store.getSnapshot("/api/listened-1"), snaps[1], "only the oldest listener-backed key is evicted");
  assert.notEqual(store.getSnapshot("/api/listened-0"), snaps[0], "hard cap evicts the oldest key despite its listener");
  for (const unsub of unsubs) unsub();
  store.dispose();
});

test("ResourceStore refreshes missing snapshot LRU recency on read", () => {
  const store = new ResourceStore();
  const hot = store.getSnapshot("/api/hot");
  for (let i = 0; i < MAX_MISSING_SNAPSHOTS - 1; i += 1) store.getSnapshot(`/api/warm-${i}`);
  assert.equal(store.getSnapshot("/api/hot"), hot);
  store.getSnapshot("/api/overflow");
  assert.equal(store.getSnapshot("/api/hot"), hot, "recently read missing snapshot is not evicted");
  store.dispose();
});
