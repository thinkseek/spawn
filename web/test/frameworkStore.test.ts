// Compatibility entrypoint for docs/ui-blueprint.md; folded lifecycle now
// lives in ./framework.test.ts. Core store contract smoke.
import assert from "node:assert/strict";
import { test } from "node:test";
import { MAX_MISSING_SNAPSHOTS, ResourceStore } from "../src/framework/store.ts";
import { FRESH, markFresh, markRevalidate, SHARED_FOR, Validated } from "../src/validated.ts";
import { topicsOf, type LiveSignal, type LiveTopic } from "../src/stream.ts";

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

const tick = () => new Promise((r) => setTimeout(r, 10));
const makeStore = (reader: Validated) =>
  new ResourceStore<LiveSignal, LiveTopic>({
    reader, markFresh, markRevalidate, resolveTopics: topicsOf,
    intervalMs: 600_000, minInvalidationGapMs: 0,
  });

test("ResourceStore SSE refresh emits max-age=1, ignores engine_output bursts, keeps manual fresh no-cache", async () => {
  const seen: Array<{ url: string; cc: string | undefined }> = [];
  let version = 0;
  const reader = new Validated(async (url, init) => {
    seen.push({ url, cc: ((init.headers ?? {}) as Record<string, string>)["Cache-Control"] });
    return new Response(JSON.stringify({ version: ++version }), { status: 200, headers: { ETag: `W/"v${version}"` } });
  });
  const store = makeStore(reader);
  const topics: LiveTopic[] = ["overview", "fleet", "attention", "approvals", "missions"];
  const releases = topics.map((t) => {
    store.register({ url: `/api/${t}`, normalize: (r) => r, topics: [t], intervalMs: 600_000 });
    return store.retain(`/api/${t}`);
  });
  await tick();
  assert.equal(seen.length, 5);
  assert.deepEqual(seen.map((s) => s.cc), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  const noisy = ["tool.started", "tool.completed", "tool.failed", "model.usage", "turn.stopped", "job.started", "job.ended"];
  for (let i = 0; i < 100; i += 1) {
    store.invalidateSignal({ kind: "event", id: i + 1, name: noisy[i % noisy.length], data: {} });
  }
  await tick();
  assert.equal(seen.length, 0);

  reader.markFreshFor("/api/fleet", 5_000);
  store.invalidateSignal({ kind: "event", id: 101, name: "control.recorded", data: { detail: { record: { type: "task.landed" } } } });
  await tick();
  assert.deepEqual(seen.map((s) => s.cc), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  store.setVisibility(false);
  store.setVisibility(true);
  await tick();
  assert.deepEqual(seen.map((s) => s.cc), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  store.setSseConnected(true);
  await tick();
  assert.deepEqual(seen.map((s) => s.cc), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  await store.refresh("/api/fleet", { fresh: true });
  assert.deepEqual(seen, [{ url: "/api/fleet", cc: FRESH }]);
  seen.length = 0;

  await store.refresh("/api/fleet");
  assert.deepEqual(seen, [{ url: "/api/fleet", cc: SHARED_FOR }]);
  seen.length = 0;

  store.resetData({ revalidate: true });
  await tick();
  assert.deepEqual(seen.map((s) => s.cc), Array(5).fill(FRESH));
  for (const rel of releases) rel();
  store.dispose();
});

test("ResourceStore coalesces concurrent SSE revalidates while manual fresh supersedes", async () => {
  const calls: Array<{ cc: string | undefined; aborted: boolean; resolve: () => void }> = [];
  const reader = new Validated((_url, init) => new Promise<Response>((resolve, reject) => {
    const entry = {
      cc: ((init.headers ?? {}) as Record<string, string>)["Cache-Control"],
      aborted: false,
      resolve: () => resolve(new Response(JSON.stringify({ ok: calls.length }), { status: 200 })),
    };
    init.signal?.addEventListener("abort", () => {
      entry.aborted = true;
      reject(new DOMException("The operation was aborted.", "AbortError"));
    });
    calls.push(entry);
  }));
  const store = makeStore(reader);
  store.register({ url: "/api/fleet", normalize: (r) => r, topics: ["fleet"], intervalMs: 600_000 });
  const release = store.retain("/api/fleet");
  await tick();
  calls[0].resolve();
  await tick();

  store.invalidateSignal({ kind: "event", id: 1, name: "execution.ended", data: {} });
  await tick();
  assert.equal(calls[1].cc, SHARED_FOR);
  store.invalidateSignal({ kind: "event", id: 2, name: "turn.failed", data: {} });
  await tick();
  assert.equal(calls[1].aborted, false);
  assert.equal(calls.length, 2);

  calls[1].resolve();
  await tick();
  assert.equal(calls[2].cc, SHARED_FOR);
  const manual = store.refresh("/api/fleet", { fresh: true });
  assert.equal(calls[2].aborted, true);
  assert.equal(calls[3].cc, FRESH);
  calls[3].resolve();
  await manual;
  release();
  store.dispose();
});
