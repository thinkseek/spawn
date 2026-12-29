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

test("ResourceStore SSE incremental refresh emits max-age=1, ignores engine_output bursts, and keeps manual refresh no-cache", async () => {
  const seen: Array<{ url: string; cacheControl: string | undefined }> = [];
  let version = 0;
  const reader = new Validated(async (url, init) => {
    const headers = (init.headers ?? {}) as Record<string, string>;
    seen.push({ url, cacheControl: headers["Cache-Control"] });
    version += 1;
    return new Response(JSON.stringify({ version }), {
      status: 200,
      headers: { ETag: `W/"v${version}"` },
    });
  });

  const store = new ResourceStore<LiveSignal, LiveTopic>({
    reader,
    markFresh,
    markRevalidate,
    resolveTopics: topicsOf,
    intervalMs: 600_000,
    minInvalidationGapMs: 0,
  });

  const dashboards: Array<{ url: string; topic: LiveTopic }> = [
    { url: "/api/overview", topic: "overview" },
    { url: "/api/fleet", topic: "fleet" },
    { url: "/api/attention", topic: "attention" },
    { url: "/api/approvals", topic: "approvals" },
    { url: "/api/missions", topic: "missions" },
  ];
  const releases = dashboards.map(({ url, topic }) => {
    store.register({ url, normalize: (r) => r, topics: [topic], intervalMs: 600_000 });
    return store.retain(url);
  });

  const tick = () => new Promise((r) => setTimeout(r, 10));
  await tick();
  assert.equal(seen.length, 5, "initial retain loads each dashboard once");
  assert.deepEqual(seen.map((s) => s.cacheControl), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  // Burst of 100 high-frequency engine_output events must cause 0 dashboard refreshes.
  const noisy = ["tool.started", "tool.completed", "tool.failed", "model.usage", "turn.stopped", "job.started", "job.ended"];
  for (let i = 0; i < 100; i += 1) {
    store.invalidateSignal({ kind: "event", id: i + 1, name: noisy[i % noisy.length], data: {} });
  }
  await tick();
  assert.equal(seen.length, 0, "100 engine_output events must trigger 0 dashboard fetches");

  // Genuine state-transition SSE event triggers incremental refresh with Cache-Control: max-age=1,
  // even when a local boot-warm fresh window is active.
  reader.markFreshFor("/api/fleet", 5_000);
  store.invalidateSignal({
    kind: "event",
    id: 101,
    name: "control.recorded",
    data: { detail: { record: { type: "task.landed" } } },
  });
  await tick();
  assert.equal(seen.length, 5, "state transition refreshes all 5 dashboard resources");
  assert.deepEqual(
    seen.map((s) => s.cacheControl),
    Array(5).fill(SHARED_FOR),
    "SSE incremental refresh must send Cache-Control: max-age=1",
  );
  seen.length = 0;

  // Visibility return and SSE reconnect catch-up also coalesce with Cache-Control: max-age=1.
  store.setVisibility(false);
  store.setVisibility(true);
  await tick();
  assert.equal(seen.length, 5);
  assert.deepEqual(seen.map((s) => s.cacheControl), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  store.setSseConnected(true);
  await tick();
  assert.equal(seen.length, 5);
  assert.deepEqual(seen.map((s) => s.cacheControl), Array(5).fill(SHARED_FOR));
  seen.length = 0;

  // Explicit user manual force-refresh MUST send Cache-Control: no-cache.
  await store.refresh("/api/fleet", { fresh: true });
  assert.deepEqual(seen, [{ url: "/api/fleet", cacheControl: FRESH }]);
  seen.length = 0;

  // Non-fresh refresh defaults to Cache-Control: max-age=1.
  await store.refresh("/api/fleet");
  assert.deepEqual(seen, [{ url: "/api/fleet", cacheControl: SHARED_FOR }]);
  seen.length = 0;

  // Auth-epoch resetData revalidation stays hard-fresh (no-cache).
  store.resetData({ revalidate: true });
  await tick();
  assert.equal(seen.length, 5);
  assert.deepEqual(seen.map((s) => s.cacheControl), Array(5).fill(FRESH));

  for (const rel of releases) rel();
  store.dispose();
});

test("ResourceStore coalesces concurrent SSE invalidations without aborting in-flight revalidate reads, while manual fresh supersedes", async () => {
  const calls: Array<{ cacheControl: string | undefined; aborted: boolean; resolve: () => void }> = [];
  const reader = new Validated((_url, init) => {
    const headers = (init.headers ?? {}) as Record<string, string>;
    return new Promise<Response>((resolve, reject) => {
      const entry = {
        cacheControl: headers["Cache-Control"],
        aborted: false,
        resolve: () => resolve(new Response(JSON.stringify({ ok: calls.length }), { status: 200 })),
      };
      init.signal?.addEventListener("abort", () => {
        entry.aborted = true;
        reject(new DOMException("The operation was aborted.", "AbortError"));
      });
      calls.push(entry);
    });
  });

  const store = new ResourceStore<LiveSignal, LiveTopic>({
    reader,
    markFresh,
    markRevalidate,
    resolveTopics: topicsOf,
    intervalMs: 600_000,
    minInvalidationGapMs: 0,
  });
  store.register({ url: "/api/fleet", normalize: (r) => r, topics: ["fleet"], intervalMs: 600_000 });
  const release = store.retain("/api/fleet");
  const tick = () => new Promise((r) => setTimeout(r, 10));
  await tick();
  calls[0].resolve();
  await tick();

  // First SSE invalidation starts a revalidate (max-age=1) read.
  store.invalidateSignal({ kind: "event", id: 1, name: "execution.ended", data: {} });
  await tick();
  assert.equal(calls.length, 2);
  assert.equal(calls[1].cacheControl, SHARED_FOR);

  // Second SSE invalidation while in flight must NOT abort the active revalidate read; it queues one follow-up.
  store.invalidateSignal({ kind: "event", id: 2, name: "turn.failed", data: {} });
  await tick();
  assert.equal(calls[1].aborted, false, "concurrent SSE invalidation must not abort active revalidate read");
  assert.equal(calls.length, 2);

  calls[1].resolve();
  await tick();
  assert.equal(calls.length, 3, "queued pendingInvalidation runs once after active revalidate settles");
  assert.equal(calls[2].cacheControl, SHARED_FOR);

  // Explicit manual force-refresh supersedes an in-flight SSE revalidate read with Cache-Control: no-cache.
  const manualPromise = store.refresh("/api/fleet", { fresh: true });
  assert.equal(calls[2].aborted, true, "manual force-refresh must supersede in-flight revalidate read");
  assert.equal(calls.length, 4);
  assert.equal(calls[3].cacheControl, FRESH);
  calls[3].resolve();
  await manualPromise;

  release();
  store.dispose();
});
