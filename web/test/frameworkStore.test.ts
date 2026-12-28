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
