import assert from "node:assert/strict";
import { test } from "node:test";

import { ResourceStore } from "../src/framework/store.ts";
import type {
  ResourceReadOptions,
  ResourceReader,
  ResourceSnapshot,
  ResourceStoreDeps,
} from "../src/framework/store.ts";
import { Validated, markFresh, type FetchLike } from "../src/validated.ts";
import { topicsOf, type LiveSignal } from "../src/stream.ts";

// ---------------------------------------------------------------------------
// Deterministic harnesses: a manual timer clock and a scripted fetch. The
// store's timers/clock/fetch are all injected, so every scheduler and
// reconciliation path runs synchronously under test control.
// ---------------------------------------------------------------------------

const T0 = 1_700_000_000_000;

/** Drain every microtask/promise chain (and the async response bodies). */
function flush(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

interface RequestRecord {
  readonly url: string;
  readonly headers: Record<string, string>;
  readonly init: RequestInit;
}

class FakeHeaders {
  private readonly map: Map<string, string>;
  constructor(headers: Record<string, string>) {
    this.map = new Map();
    for (const [key, value] of Object.entries(headers)) this.map.set(key.toLowerCase(), value);
  }
  get(name: string): string | null {
    return this.map.get(name.toLowerCase()) ?? null;
  }
}

class FakeResponse {
  readonly status: number;
  readonly ok: boolean;
  readonly headers: FakeHeaders;
  private readonly body: unknown;
  constructor(status: number, body: unknown, headers: Record<string, string> = {}) {
    this.status = status;
    this.ok = status >= 200 && status < 300;
    this.body = body;
    this.headers = new FakeHeaders(headers);
  }
  async json(): Promise<unknown> {
    return this.body;
  }
  async arrayBuffer(): Promise<ArrayBuffer> {
    return new ArrayBuffer(0);
  }
}

type FetchHandler = (req: RequestRecord, index: number) => FakeResponse | Promise<FakeResponse>;

class ScriptedFetch {
  readonly requests: RequestRecord[] = [];
  handler: FetchHandler;
  constructor(handler: FetchHandler) {
    this.handler = handler;
  }
  readonly fetcher: FetchLike = async (url, init) => {
    const headers = { ...(((init?.headers as Record<string, string> | undefined) ?? {}) as Record<string, string>) };
    const req: RequestRecord = { url, headers, init: init ?? {} };
    this.requests.push(req);
    return (await this.handler(req, this.requests.length - 1)) as unknown as Response;
  };
}

interface ControlledCall {
  readonly request: RequestRecord;
  readonly signal: AbortSignal;
  resolve(response: FakeResponse): void;
  reject(error: unknown): void;
}

/** A fetch whose responses are settled explicitly by index, so overlapping
 * reads can be resolved out of order (the stale one last) and abort signals
 * inspected. The deferred promise is NOT tied to the signal, mirroring a
 * fetch whose response arrives after an abort was requested. */
class ControlledFetch {
  readonly requests: RequestRecord[] = [];
  readonly calls: ControlledCall[] = [];
  readonly fetcher: FetchLike = async (url, init) => {
    const headers = { ...(((init?.headers as Record<string, string> | undefined) ?? {}) as Record<string, string>) };
    const request: RequestRecord = { url, headers, init: init ?? {} };
    this.requests.push(request);
    const signal = (init?.signal as AbortSignal | undefined) ?? new AbortController().signal;
    let resolve!: (response: FakeResponse) => void;
    let reject!: (error: unknown) => void;
    const promise = new Promise<FakeResponse>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    this.calls.push({
      request,
      signal,
      resolve: (response) => resolve(response),
      reject: (error) => reject(error),
    });
    return promise as unknown as Response;
  };
  resolve(index: number, response: FakeResponse): void {
    this.calls[index].resolve(response);
  }
  reject(index: number, error: unknown): void {
    this.calls[index].reject(error);
  }
  resolveAll(response: FakeResponse): void {
    for (const call of this.calls) call.resolve(response);
  }
}

class ManualClock {
  now = T0;
  private readonly timers = new Map<number, { id: number; cb: () => void; at: number }>();
  private nextId = 1;
  readonly setTimer = (cb: () => void, delayMs: number): number => {
    const id = this.nextId += 1;
    this.timers.set(id, { id, cb, at: this.now + delayMs });
    return id;
  };
  readonly clearTimer = (handle: unknown): void => {
    if (typeof handle === "number") this.timers.delete(handle);
  };
  get pendingTimers(): number {
    return this.timers.size;
  }
  /** Advance the clock, firing every timer due by the target in due order. */
  advance(ms: number): void {
    const target = this.now + ms;
    const due = [...this.timers.values()]
      .filter((timer) => timer.at <= target)
      .sort((a, b) => a.at - b.at || a.id - b.id);
    for (const timer of due) {
      if (!this.timers.has(timer.id)) continue;
      this.timers.delete(timer.id);
      this.now = timer.at;
      timer.cb();
    }
    this.now = target;
  }
}

function jsonOk(body: unknown, etag?: string): FakeResponse {
  return new FakeResponse(200, body, etag ? { ETag: etag } : {});
}

function makeStore(
  clock: ManualClock,
  fetch: FetchLike,
  extra: ResourceStoreDeps<LiveSignal, string> = {},
): ResourceStore<LiveSignal, string> {
  // The decoupled kernel takes its ETag/304 reader, fresh-signal marker and
  // signal→topics resolver as injections — exactly the production wiring
  // in web/src/appStore.ts (reader = api.ts's shared Validated `reads`).
  return new ResourceStore<LiveSignal, string>({
    reader: new Validated(fetch),
    markFresh,
    resolveTopics: topicsOf,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    now: () => clock.now,
    ...extra,
  });
}

const normalizeNumber = (raw: unknown): { n: number } => ({ n: (raw as { n: number }).n });

// ---------------------------------------------------------------------------

test("retain starts one read with max-age=1 and no ETag; snapshots advance only on change", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({ n: 1 }, "v1"));
  const store = makeStore(clock, sf.fetcher, { headers: () => ({ Authorization: "Bearer token" }) });
  const handle = store.register<{ n: number }>({ url: "/api/thing", normalize: normalizeNumber });

  const revisions: number[] = [];
  const unsubscribe = store.subscribe(() => revisions.push(handle.snapshot().revision));
  assert.equal(handle.snapshot().status, "idle");
  assert.equal(handle.snapshot().revision, 0);

  const release = handle.retain();
  // The read is dispatched synchronously up to the fetch call.
  assert.equal(sf.requests.length, 1);
  const first = sf.requests[0];
  assert.equal(first.url, "/api/thing");
  assert.equal(first.headers["Cache-Control"], "max-age=1");
  assert.equal(first.headers["Authorization"], "Bearer token");
  assert.equal(first.headers["If-None-Match"], undefined);
  // The loading bump published revision 1.
  assert.equal(handle.snapshot().status, "loading");
  assert.equal(handle.snapshot().revision, 1);

  await flush();
  const ready = handle.snapshot();
  assert.equal(ready.status, "ready");
  assert.deepEqual(ready.data, { n: 1 });
  assert.equal(ready.etag, "v1");
  assert.equal(ready.revision, 2);
  assert.equal(ready.error, null);
  assert.ok(ready.updatedAt !== null);
  assert.deepEqual(revisions, [1, 2]);

  // A second retain is a second claim, not a second read; the release is
  // idempotent and the last release stops the poll timer.
  const release2 = handle.retain();
  assert.equal(sf.requests.length, 1);
  release();
  assert.equal(clock.pendingTimers, 1); // still claimed once
  release2();
  assert.equal(clock.pendingTimers, 0);
  release(); // idempotent: no throw, refcount stays clamped
  unsubscribe();
  store.dispose();
});

test("a 304 keeps the same normalized references but publishes an updatedAt confirmation (issue #484 item 2)", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch((_req, index) => {
    if (index === 0) return jsonOk({ n: 42 }, "etag-1");
    if (index === 1) return new FakeResponse(304, null);
    return jsonOk({ n: 43 }, "etag-2");
  });
  // A long poll cadence keeps the armed routine timer out of the clock jump
  // below; the test drives refreshes explicitly.
  const store = makeStore(clock, sf.fetcher, { intervalMs: 600_000 });
  const handle = store.register<{ n: number }>({
    url: "/api/unchanged",
    normalize: normalizeNumber,
    intervalMs: 600_000,
  });
  const release = handle.retain();
  await flush();

  const firstData = handle.snapshot().data;
  const firstServer = handle.snapshot().serverData;
  const revisionAfterFirst = handle.snapshot().revision;
  const firstUpdatedAt = handle.snapshot().updatedAt;
  assert.deepEqual(firstData, { n: 42 });
  assert.equal(firstUpdatedAt, T0);

  let emits = 0;
  store.subscribe(() => {
    emits += 1;
  });

  // Advance the injected clock past the first fold so the 304 confirmation
  // has a visibly later updatedAt (still far under the 600 s poll deadline).
  clock.advance(500);

  // Non-fresh revalidation carries the ETag and accepts 304. The reader's
  // structural sharing returns the SAME normalized object; the store now
  // publishes the confirmation and advances updatedAt while the data and
  // serverData references stay stable (issue #484 item 2).
  const refreshed = await handle.refresh();
  assert.deepEqual(refreshed, { n: 42 });
  assert.equal(sf.requests[1].headers["If-None-Match"], "etag-1");
  assert.equal(sf.requests[1].headers["Cache-Control"], "max-age=1");
  assert.equal(handle.snapshot().data, firstData, "304 keeps the same normalized object");
  assert.equal(handle.snapshot().serverData, firstServer, "serverData reference stays stable");
  assert.equal(
    handle.snapshot().revision,
    revisionAfterFirst + 1,
    "the 304 confirmation publishes one revision",
  );
  assert.equal(emits, 1, "the 304 confirmation notifies exactly once");
  assert.equal(handle.snapshot().updatedAt, T0 + 500, "updatedAt advances on a 304 confirmation");
  assert.ok((handle.snapshot().updatedAt ?? 0) > (firstUpdatedAt ?? 0));

  // A real new answer changes the data and publishes exactly once more.
  const next = await handle.refresh({ fresh: true });
  assert.deepEqual(next, { n: 43 });
  assert.equal(sf.requests[2].headers["Cache-Control"], "no-cache");
  assert.equal(sf.requests[2].headers["If-None-Match"], "etag-1");
  assert.deepEqual(handle.snapshot().data, { n: 43 });
  assert.equal(handle.snapshot().etag, "etag-2");
  assert.equal(handle.snapshot().revision, revisionAfterFirst + 2);
  assert.equal(emits, 2);

  release();
  store.dispose();
});

test("invalidateTopics fans out to active tagged URLs with fresh ETag reads; signals map via topicsOf", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch((req) => {
    const etag =
      req.url === "/api/missions" ? "et-m" : req.url === "/api/nodes" ? "et-n" : req.url === "/api/overview" ? "et-o" : "et-p";
    return jsonOk({ url: req.url }, etag);
  });
  const store = makeStore(clock, sf.fetcher);
  const missions = store.register({ url: "/api/missions", normalize: (r: unknown) => r, topics: ["missions"] });
  const nodes = store.register({ url: "/api/nodes", normalize: (r: unknown) => r, topics: ["nodes"] });
  const overview = store.register({ url: "/api/overview", normalize: (r: unknown) => r, topics: ["overview"] });
  const plain = store.register({ url: "/api/plain", normalize: (r: unknown) => r });
  // Registration is keyed per URL: a repeat registration returns the same
  // handle/entry (no duplicate map slot). Wave 6 Slice 2 makes a repeat
  // registration a LIVE UPDATE (normalizer/topics/cadence refresh); here
  // the tags are unchanged so the fan-out graph below stays pinned, while a
  // changed normalizer is accepted without resetting the entry. Topic
  // reconciliation and cadence re-arming are covered by the dedicated
  // live-update regression tests below.
  const missionsAgain = store.register({
    url: "/api/missions",
    normalize: (r: unknown) => ({ ...(r as object), duplicate: true }),
    topics: ["missions"],
  });
  assert.equal(missionsAgain.url, "/api/missions");
  assert.equal(store.has("/api/missions"), true);

  const relM = missions.retain();
  const relN = nodes.retain();
  const relO = overview.retain();
  const relP = plain.retain();
  assert.equal(sf.requests.length, 4);
  await flush();

  assert.deepEqual(store.urlsForTopic("missions"), ["/api/missions"]);
  assert.deepEqual(store.urlsForTopic("nodes"), ["/api/nodes"]);
  assert.deepEqual(store.urlsForTopic("overview"), ["/api/overview"]);

  // Release overview: topic invalidation must skip inactive resources.
  relO();
  const before = sf.requests.length;
  store.invalidateTopics("overview");
  assert.equal(sf.requests.length, before, "inactive tagged URL is not revalidated");

  store.invalidateTopics("missions");
  assert.equal(sf.requests.length, before + 1);
  const missionInvalidation = sf.requests.at(-1)!;
  assert.equal(missionInvalidation.url, "/api/missions");
  assert.equal(missionInvalidation.headers["Cache-Control"], "no-cache");
  assert.equal(missionInvalidation.headers["If-None-Match"], "et-m");
  await flush();

  // A union of topics kicks every active member once per URL.
  const countBeforeUnion = sf.requests.length;
  store.invalidateTopics(["nodes", "missions"]);
  const unionUrls = sf.requests.slice(countBeforeUnion).map((req) => req.url).sort();
  assert.deepEqual(unionUrls, ["/api/missions", "/api/nodes"]);
  for (const req of sf.requests.slice(countBeforeUnion)) {
    assert.equal(req.headers["Cache-Control"], "no-cache");
    assert.ok(req.headers["If-None-Match"]);
  }
  await flush();

  // A resync signal maps to ALL_TOPICS: active tagged resources refresh;
  // the untagged URL is not in any topic index and stays untouched.
  const countBeforeResync = sf.requests.length;
  const resync: LiveSignal = { kind: "resync", reason: "server_reset", latest_event_id: 12 };
  store.invalidateSignal(resync);
  const resyncUrls = sf.requests.slice(countBeforeResync).map((req) => req.url).sort();
  assert.deepEqual(resyncUrls, ["/api/missions", "/api/nodes"]);
  await flush();

  // A status signal maps to no topics.
  const countBeforeStatus = sf.requests.length;
  const status: LiveSignal = {
    kind: "status",
    status: { state: "live", retry_at_ms: null, attempt: 0, error: null, leader: true, last_event_id: 12 },
  };
  store.invalidateSignal(status);
  assert.equal(sf.requests.length, countBeforeStatus);

  relM();
  relN();
  relP();
  store.dispose();
});

test("visibility/SSE-aware scheduler cadence and immediate recovery transitions", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({ n: 1 }, "v1"));
  const store = makeStore(clock, sf.fetcher); // visible + SSE down defaults
  assert.equal(store.isVisible, true);
  assert.equal(store.isSseConnected, false);
  const handle = store.register<{ n: number }>({ url: "/api/poll", normalize: normalizeNumber });
  const release = handle.retain();

  assert.equal(sf.requests.length, 1); // immediate read
  assert.equal(sf.requests[0].headers["Cache-Control"], "max-age=1");
  await flush();
  assert.equal(clock.pendingTimers, 1); // 2000 ms fast poll armed

  clock.advance(1_999);
  assert.equal(sf.requests.length, 1);
  clock.advance(1);
  assert.equal(sf.requests.length, 2); // 2 s poll
  assert.equal(sf.requests[1].headers["Cache-Control"], "max-age=1");
  assert.equal(sf.requests[1].headers["If-None-Match"], "v1");
  await flush();
  assert.equal(clock.pendingTimers, 1);

  // SSE healthy: immediate fresh recovery read, then the 4× backstop.
  store.setSseConnected(true);
  assert.equal(store.isSseConnected, true);
  assert.equal(sf.requests.length, 3);
  assert.equal(sf.requests[2].headers["Cache-Control"], "no-cache");
  await flush();

  clock.advance(7_999);
  assert.equal(sf.requests.length, 3);
  clock.advance(1);
  assert.equal(sf.requests.length, 4); // 8 s backstop poll
  assert.equal(sf.requests[3].headers["Cache-Control"], "max-age=1");
  await flush();

  // Hidden + SSE healthy: polling pauses entirely.
  store.setVisibility(false);
  assert.equal(store.isVisible, false);
  assert.equal(clock.pendingTimers, 0);
  clock.advance(120_000);
  assert.equal(sf.requests.length, 4);

  // SSE drops while hidden: immediate fresh read, then the 60 s slow cadence.
  store.setSseConnected(false);
  assert.equal(sf.requests.length, 5);
  assert.equal(sf.requests[4].headers["Cache-Control"], "no-cache");
  await flush();

  clock.advance(59_999);
  assert.equal(sf.requests.length, 5);
  clock.advance(1);
  assert.equal(sf.requests.length, 6); // 60 s hidden poll
  assert.equal(sf.requests[5].headers["Cache-Control"], "max-age=1");
  await flush();

  // Return to visible: immediate fresh revalidation, then the 2 s fast loop.
  store.setVisibility(true);
  assert.equal(store.isVisible, true);
  assert.equal(sf.requests.length, 7);
  assert.equal(sf.requests[6].headers["Cache-Control"], "no-cache");
  await flush();

  clock.advance(1_999);
  assert.equal(sf.requests.length, 7);
  clock.advance(1);
  assert.equal(sf.requests.length, 8); // 2 s poll again
  assert.equal(sf.requests[7].headers["Cache-Control"], "max-age=1");

  // Same-value transitions are no-ops.
  const timersBefore = clock.pendingTimers;
  store.setVisibility(true);
  store.setSseConnected(false);
  assert.equal(clock.pendingTimers, timersBefore);
  assert.equal(sf.requests.length, 8);

  release();
  store.dispose();
});

test("a failed first read records the error and the poll loop recovers", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch((_req, index) =>
    index === 0 ? new FakeResponse(500, { error: "boom" }) : jsonOk({ n: 7 }, "e7"),
  );
  const store = makeStore(clock, sf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/flaky", normalize: normalizeNumber });
  const release = handle.retain();
  await flush();

  const failed = handle.snapshot();
  assert.equal(failed.status, "error");
  assert.ok(failed.error instanceof Error);
  assert.equal(failed.error?.message, "HTTP 500: boom");
  assert.equal(failed.data, null);
  assert.equal(sf.requests[0].headers["Cache-Control"], "max-age=1");
  assert.equal(clock.pendingTimers, 1, "the loop keeps scheduling after failure");

  clock.advance(2_000);
  await flush();
  const recovered = handle.snapshot();
  assert.equal(recovered.status, "ready");
  assert.equal(recovered.error, null);
  assert.deepEqual(recovered.data, { n: 7 });
  assert.equal(recovered.etag, "e7");

  release();
  store.dispose();
});

test("optimistic overlays stack, reconcile atomically on commit and roll back deterministically", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch((_req, index) =>
    index === 0 ? jsonOk({ n: 1 }, "e1") : jsonOk({ n: 100 }, "e2"),
  );
  const store = makeStore(clock, sf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/counter", normalize: normalizeNumber });
  const seed = store.register<{ n: number }>({ url: "/api/seed", normalize: normalizeNumber, initial: { n: 0 } });

  // A seeded resource is ready before any fetch and can take an overlay.
  assert.equal(seed.snapshot().status, "ready");
  assert.deepEqual(seed.snapshot().data, { n: 0 });
  assert.equal(sf.requests.length, 0);

  const release = handle.retain();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  const serverRef = handle.snapshot().serverData;
  const revisionAtReady = handle.snapshot().revision;

  let emits = 0;
  store.subscribe(() => {
    emits += 1;
  });

  // Overlays compose in application order.
  const id1 = store.applyOptimistic("/api/counter", (d) => ({ n: d.n + 1 }));
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(handle.snapshot().optimistic, true);
  assert.equal(emits, 1);

  const id2 = store.applyOptimistic("/api/counter", (d) => ({ n: d.n * 10 }));
  assert.deepEqual(handle.snapshot().data, { n: 20 });
  assert.equal(emits, 2);

  // An identity mutator still records the overlay and republishes the
  // overlay-set change (the `optimistic` flag); the chain is recomputed
  // deterministically from server truth, so the composed value is unchanged.
  const id3 = store.applyOptimistic("/api/counter", (d) => d);
  assert.deepEqual(handle.snapshot().data, { n: 20 });
  assert.equal(handle.snapshot().optimistic, true);
  assert.equal(emits, 3);

  // The cached snapshot object is stable until a bump.
  const stableSnapshot: ResourceSnapshot<{ n: number }> = handle.snapshot();
  assert.equal(handle.snapshot(), stableSnapshot);

  // Duplicate ids and pre-server applies fail loudly.
  assert.throws(() => store.applyOptimistic("/api/counter", (d) => d, { id: id1 }), /duplicate optimistic mutation/);
  store.register({ url: "/api/late", normalize: normalizeNumber });
  assert.throws(() => store.applyOptimistic("/api/late", (d) => d), /before the first read/);

  // Seeded resource overlay works without a read.
  store.applyOptimistic("/api/seed", (d) => ({ n: d.n + 1 }), { id: "seed-1" });
  assert.deepEqual(seed.snapshot().data, { n: 1 });
  assert.equal(emits, 4);
  assert.equal(sf.requests.length, 1, "seeded URL still has no fetch");

  // Commit id2: a quiet fresh revalidation replaces server truth, then the
  // one mutation is removed and a single snapshot is published.
  const commitRequestCount = sf.requests.length;
  await store.commitMutation(id2);
  assert.equal(sf.requests.length, commitRequestCount + 1);
  const commitReq = sf.requests.at(-1)!;
  assert.equal(commitReq.headers["Cache-Control"], "no-cache");
  assert.equal(commitReq.headers["If-None-Match"], "e1");
  // Remaining overlays id1 (+1) and id3 (identity) compose over server 100.
  assert.deepEqual(handle.snapshot().serverData, { n: 100 });
  assert.equal(handle.snapshot().etag, "e2");
  assert.deepEqual(handle.snapshot().data, { n: 101 });
  assert.equal(handle.snapshot().optimistic, true);
  assert.equal(emits, 5, "the quiet read does not emit; the reconcile bump emits once");
  assert.ok(handle.snapshot().revision > revisionAtReady);

  // Roll back id1: id3 (identity) still overlays, so data is server truth.
  store.rollbackMutation(id1);
  assert.deepEqual(handle.snapshot().data, { n: 100 });
  assert.equal(handle.snapshot().optimistic, true);
  assert.equal(emits, 6);
  assert.equal(handle.snapshot().data, handle.snapshot().serverData);

  // Rolling back the last overlay clears the optimistic flag.
  store.rollbackMutation(id3);
  assert.deepEqual(handle.snapshot().data, { n: 100 });
  assert.equal(handle.snapshot().optimistic, false);
  assert.equal(emits, 7);

  // Unknown rollback ids are idempotent no-ops.
  store.rollbackMutation(id1);
  store.rollbackMutation("never-existed");
  assert.equal(emits, 7);

  // rollbackAll targets one URL.
  store.rollbackAll("/api/seed");
  assert.equal(seed.snapshot().optimistic, false);
  assert.deepEqual(seed.snapshot().data, { n: 0 });
  assert.equal(emits, 8);
  store.rollbackAll(); // nothing pending anywhere → no emit
  assert.equal(emits, 8);

  assert.notEqual(serverRef, handle.snapshot().serverData); // reconciled reference
  release();
  store.dispose();
});

test("a failed commit keeps the overlay and rejects; rollback restores server data", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch((_req, index) =>
    index === 0 ? jsonOk({ n: 1 }, "e1") : new FakeResponse(500, { error: "reconcile failed" }),
  );
  const store = makeStore(clock, sf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/counter", normalize: normalizeNumber });
  const release = handle.retain();
  await flush();

  const id = store.applyOptimistic("/api/counter", (d) => ({ n: d.n + 10 }));
  assert.deepEqual(handle.snapshot().data, { n: 11 });

  await assert.rejects(store.commitMutation(id), /HTTP 500: reconcile failed/);
  const afterFailure = handle.snapshot();
  assert.deepEqual(afterFailure.data, { n: 11 }, "overlay survives a failed reconciliation");
  assert.equal(afterFailure.optimistic, true);
  assert.equal(afterFailure.status, "ready", "previously loaded resource stays ready");
  assert.equal(afterFailure.error?.message, "HTTP 500: reconcile failed");

  // The mutation is still pending and can be rolled back.
  store.rollbackMutation(id);
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(handle.snapshot().optimistic, false);

  // A later successful refresh clears the recorded error.
  sf.handler = () => jsonOk({ n: 2 }, "e2");
  const data = await handle.refresh({ fresh: true });
  assert.deepEqual(data, { n: 2 });
  assert.equal(handle.snapshot().error, null);
  assert.equal(handle.snapshot().etag, "e2");

  release();
  store.dispose();
});

test("getSnapshot for an unregistered URL returns one stable idle snapshot", () => {
  const store = new ResourceStore();
  const a = store.getSnapshot("/api/ghost");
  const b = store.getSnapshot("/api/ghost");
  assert.equal(a, b);
  assert.equal(a.status, "idle");
  assert.equal(a.data, null);
  assert.equal(a.optimistic, false);
  assert.notEqual(store.getSnapshot("/api/other"), a);
  store.dispose();
});

test("dispose clears timers and aborts an in-flight read; no work is scheduled afterwards", async () => {
  const clock = new ManualClock();
  let capturedSignal: AbortSignal | null = null;
  let resolveRead: ((response: FakeResponse) => void) | null = null;
  const pendingFetch: FetchLike = (url, init) => {
    capturedSignal = init?.signal ?? null;
    return new Promise<Response>((resolve) => {
      resolveRead = resolve as unknown as (response: FakeResponse) => void;
    });
  };
  const store = makeStore(clock, pendingFetch);
  const handle = store.register({ url: "/api/inflight", normalize: (raw: unknown) => raw });
  const release = handle.retain();
  assert.ok(capturedSignal);
  assert.equal(capturedSignal?.aborted, false);
  assert.equal(clock.pendingTimers, 0); // read still in flight

  store.dispose();
  assert.equal(capturedSignal?.aborted, true);
  assert.equal(clock.pendingTimers, 0);

  // Resolving the abandoned read must not resurrect scheduling or throw.
  resolveRead?.(jsonOk({ ok: true }, "z"));
  await flush();
  assert.equal(clock.pendingTimers, 0);

  // Post-dispose invalidation is a no-op.
  store.invalidateTopics("missions");
  clock.advance(60_000);
  assert.equal(clock.pendingTimers, 0);

  release();
});

// ---------------------------------------------------------------------------
// R2 race regressions (PR #471 P1-1 / P1-2)
// ---------------------------------------------------------------------------

test("a stale overlapping read resolving after a fresh one never overwrites snapshot or the Validated ETag", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/race", normalize: normalizeNumber });
  const release = handle.retain();

  // Read 0: the initial load, settled with ETag e1.
  assert.equal(cf.requests.length, 1);
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(handle.snapshot().etag, "e1");
  assert.equal(store.validated.etagOf("/api/race"), "e1");

  // Read 1: an older poll/refresh that stays in flight (carries If-None-Match
  // e1). It is the slow old response.
  const oldRead = handle.refresh();
  assert.equal(cf.requests.length, 2);
  assert.equal(cf.calls[1].request.headers["If-None-Match"], "e1");
  assert.equal(cf.calls[1].signal.aborted, false);

  // Read 2: a newer SSE/fresh revalidation that starts after it and resolves
  // first with e2. Starting it supersedes (aborts) the older read.
  const newRead = handle.refresh({ fresh: true });
  assert.equal(cf.requests.length, 3);
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[1].signal.aborted, true, "the prior controller is aborted on supersession");

  cf.resolve(2, jsonOk({ n: 2 }, "e2"));
  await flush();
  await newRead;
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(handle.snapshot().etag, "e2");
  assert.equal(store.validated.etagOf("/api/race"), "e2", "the fresh ETag is kept");

  const revisionAfterFresh = handle.snapshot().revision;
  let lateEmits = 0;
  store.subscribe(() => {
    lateEmits += 1;
  });

  // The slow old read finally settles with the OLDER answer e1. Without the
  // sequence token + isCurrent guard it would fold {n:1}/e1 over the fresh
  // snapshot and overwrite Validated's kept ETag.
  cf.resolve(1, jsonOk({ n: 1 }, "e1"));
  await flush();
  await oldRead;
  await flush();

  assert.deepEqual(handle.snapshot().data, { n: 2 }, "stale data must not fold");
  assert.equal(handle.snapshot().etag, "e2", "stale ETag must not restore the snapshot");
  assert.equal(store.validated.etagOf("/api/race"), "e2", "Validated kept ETag stays fresh (e2, not e1)");
  assert.equal(handle.snapshot().revision, revisionAfterFresh, "the stale read emits no snapshot change");
  assert.equal(lateEmits, 0);

  release();
  store.dispose();
});

test("a stale overlapping 304 after a fresh answer is rejected by the isCurrent epoch guard", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/race304", normalize: normalizeNumber });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();

  const oldRead = handle.refresh(); // read 1, pending
  const freshRead = handle.refresh({ fresh: true }); // read 2, supersedes read 1
  cf.resolve(2, jsonOk({ n: 2 }, "e2"));
  await flush();
  await freshRead;
  assert.equal(store.validated.etagOf("/api/race304"), "e2");

  // The superseded poll answers 304 against the now-fresh kept entry.
  cf.resolve(1, new FakeResponse(304, null));
  await flush();
  await oldRead;
  await flush();

  assert.equal(handle.snapshot().etag, "e2");
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(store.validated.etagOf("/api/race304"), "e2");

  release();
  store.dispose();
});

test("dispose aborts every overlapping read controller and emits nothing after disposal", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register({ url: "/api/multi", normalize: (raw: unknown) => raw });
  const release = handle.retain();
  assert.equal(cf.requests.length, 1);

  // Two more overlapping reads on the same entry; none settle yet.
  const read1 = handle.refresh();
  const read2 = handle.refresh({ fresh: true });
  assert.equal(cf.requests.length, 3);
  const signals = cf.calls.map((call) => call.signal);
  assert.equal(signals.every((signal) => signal instanceof AbortSignal), true);

  const revisionAtDispose = handle.snapshot().revision;
  store.dispose();

  // Every captured controller — including the superseded ones still pending —
  // is aborted by dispose.
  for (const signal of signals) assert.equal(signal.aborted, true);

  // A listener attached after dispose must never be called by the settling
  // reads or their promise chains.
  let postDisposeEmits = 0;
  store.subscribe(() => {
    postDisposeEmits += 1;
  });

  cf.resolveAll(jsonOk({ ok: true }, "z"));
  await flush();
  await flush();
  await Promise.allSettled([read1, read2]);
  await flush();

  assert.equal(postDisposeEmits, 0, "no snapshot emissions after dispose");
  assert.equal(handle.snapshot().revision, revisionAtDispose, "no revision after dispose");
  assert.equal(clock.pendingTimers, 0);

  release();
});

test("a stale commit after rollback and same-id retry keeps the retry overlay active", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/counter", normalize: normalizeNumber });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  // First optimistic update with external id "op-1".
  const firstId = store.applyOptimistic(
    "/api/counter",
    (d) => ({ n: d.n + 10 }),
    { id: "op-1" },
  );
  assert.equal(firstId, "op-1");
  assert.deepEqual(handle.snapshot().data, { n: 11 });

  // Its commit starts a quiet fresh read that stays in flight.
  const commit = store.commitMutation("op-1");
  assert.equal(cf.requests.length, 2);
  assert.equal(cf.calls[1].request.headers["Cache-Control"], "no-cache");

  // The caller rolls the first update back mid-flight and retries with the
  // SAME external id: a brand-new record/token.
  store.rollbackMutation("op-1");
  assert.deepEqual(handle.snapshot().data, { n: 1 }, "rollback drops the first overlay");
  const retryId = store.applyOptimistic(
    "/api/counter",
    (d) => ({ n: d.n + 100 }),
    { id: "op-1" },
  );
  assert.equal(retryId, "op-1");
  assert.deepEqual(handle.snapshot().data, { n: 101 }, "retry overlay composes over server 1");
  assert.equal(handle.snapshot().optimistic, true);

  // The stale first commit's reconciliation read settles with fresh server
  // truth e2 ({n:100}). The stale commit must reconcile server state but must
  // NOT remove the retry's record (same external id, different token).
  cf.resolve(1, jsonOk({ n: 100 }, "e2"));
  await flush();
  await commit;
  await flush();

  const settled = handle.snapshot();
  assert.deepEqual(settled.serverData, { n: 100 }, "the commit's fresh server truth folds");
  assert.equal(settled.etag, "e2");
  assert.equal(settled.optimistic, true, "the retry overlay survives the stale commit");
  assert.deepEqual(settled.data, { n: 200 }, "retry overlay (+100) recomposes over reconciled server 100");

  // The id map now points at the retry record: rolling back the id removes
  // exactly the retry overlay and returns to server truth.
  store.rollbackMutation("op-1");
  assert.deepEqual(handle.snapshot().data, { n: 100 });
  assert.equal(handle.snapshot().optimistic, false);
  await assert.rejects(store.commitMutation("op-1"), /unknown optimistic mutation/);

  release();
  store.dispose();
});

// ---------------------------------------------------------------------------
// R3 P1 regression (Mac24 Codex High CR R2): a cancelled reconciliation must
// not discard an optimistic update. An SSE invalidation supersedes the read
// started by commitMutation; the commit must follow the replacement read and
// only remove its captured record on a current, successful reconciliation.
// ---------------------------------------------------------------------------

function abortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

test("R3-1: SSE abort of the commit read + replacement 503 keeps the overlay and same-id retry recovers", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/topics-r3-1",
    normalize: normalizeNumber,
    topics: ["topics-r3"],
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  // Record the effective `n` at every publication so the intermediate
  // snapshots prove the overlay never reverts to the stale cached server.
  const seen: number[] = [];
  store.subscribe(() => {
    seen.push((handle.snapshot().data as { n: number } | null)?.n ?? -1);
  });

  const id = store.applyOptimistic(
    "/api/topics-r3-1",
    (d) => ({ n: d.n + 10 }),
    { id: "op-r3-1" },
  );
  assert.equal(id, "op-r3-1");
  assert.deepEqual(handle.snapshot().data, { n: 11 });
  assert.deepEqual(seen, [11]);

  // Call 1: the commit's quiet fresh (no-cache) reconciliation read.
  const commit = store.commitMutation("op-r3-1");
  assert.equal(cf.requests.length, 2);
  assert.equal(cf.calls[1].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[1].signal.aborted, false);

  // Call 2: a fresh replacement read driven by an explicit fresh refresh.
  // Under the R2 P1-2 coalescing rule a topic invalidation while a fresh read
  // is in flight only marks pendingInvalidation (it no longer aborts the
  // active read); the supersession/hand-off race is therefore driven here by
  // the same direct fresh read the commit joins. Starting it supersedes and
  // aborts the commit's read (call 1).
  const replacement = handle.refresh({ fresh: true });
  replacement.catch(() => undefined);
  assert.equal(cf.requests.length, 3);
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[1].signal.aborted, true, "the commit read is aborted by the replacement");

  // The aborted commit read settles as a supersession (a real fetch rejects
  // with AbortError once its signal aborts; the controlled harness settles
  // the deferred explicitly because it is not tied to the signal).
  cf.reject(1, abortError());
  await flush();

  // The replacement read returns HTTP 503. The commit must reject with that
  // error while leaving the optimistic record and snapshot intact.
  cf.resolve(2, new FakeResponse(503, { error: "upstream unavailable" }));
  await assert.rejects(commit, /HTTP 503: upstream unavailable/);
  await flush();

  const failed = handle.snapshot();
  assert.equal(failed.status, "ready", "the previously loaded resource stays ready");
  assert.equal(failed.error?.message, "HTTP 503: upstream unavailable");
  assert.equal(failed.optimistic, true, "the optimistic overlay survives the replacement 503");
  assert.deepEqual(failed.data, { n: 11 }, "snapshot must not revert to the stale cached server {n:1}");
  assert.deepEqual(failed.serverData, { n: 1 });
  // apply publish (11) + the 503 error publish recomposing the overlay (11).
  assert.deepEqual(seen, [11, 11]);

  // Upstream recovers. Retrying the SAME external id must find the still
  // pending captured record — the old bug deleted it when the cancelled read
  // returned the cached value, producing `unknown optimistic mutation`.
  const retry = store.commitMutation("op-r3-1");
  assert.equal(cf.requests.length, 4, "the retry starts a fresh reconciliation read");
  cf.resolve(3, jsonOk({ n: 50 }, "e3"));
  await retry;
  await flush();

  const recovered = handle.snapshot();
  assert.deepEqual(recovered.serverData, { n: 50 });
  assert.equal(recovered.etag, "e3");
  assert.equal(recovered.error, null);
  assert.equal(recovered.optimistic, false, "the overlay is removed by the successful retry");
  assert.deepEqual(recovered.data, { n: 50 });
  assert.deepEqual(seen, [11, 11, 50]);

  release();
  store.dispose();
});

test("R3-2: SSE abort of the commit read + replacement 200 reconciles new server state and removes the overlay once", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/topics-r3-2",
    normalize: normalizeNumber,
    topics: ["topics-r3-2"],
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();

  const seen: number[] = [];
  store.subscribe(() => {
    seen.push((handle.snapshot().data as { n: number } | null)?.n ?? -1);
  });

  const id = store.applyOptimistic(
    "/api/topics-r3-2",
    (d) => ({ n: d.n + 10 }),
    { id: "op-r3-2" },
  );
  assert.equal(id, "op-r3-2");

  const commit = store.commitMutation("op-r3-2");
  assert.equal(cf.requests.length, 2);

  // Explicit fresh replacement (see R3-1 note): supersedes/aborts the commit
  // read instead of going through the P1-2 burst-coalescing kick path.
  const replacement = handle.refresh({ fresh: true });
  replacement.catch(() => undefined);
  assert.equal(cf.requests.length, 3);
  assert.equal(cf.calls[1].signal.aborted, true);

  cf.reject(1, abortError());
  await flush();

  // The replacement read succeeds with updated server state {n:200}.
  cf.resolve(2, jsonOk({ n: 200 }, "e3"));
  await commit;
  await flush();

  const settled = handle.snapshot();
  assert.deepEqual(settled.serverData, { n: 200 }, "the replacement server truth folds");
  assert.equal(settled.etag, "e3");
  assert.equal(settled.optimistic, false, "the captured overlay is removed after reconciliation");
  assert.deepEqual(settled.data, { n: 200 });
  // apply publish → 11; the replacement fold publishes with the overlay
  // STILL present over the new server → 210 (never the stale revert to 1);
  // the commit's single reconcile bump removes the overlay → 200.
  assert.deepEqual(seen, [11, 210, 200]);

  // The id was consumed exactly once by the successful commit.
  await assert.rejects(store.commitMutation("op-r3-2"), /unknown optimistic mutation/);

  release();
  store.dispose();
});

test("R3-3: dispose during an in-flight commit rejects AbortError, keeps the overlay and emits nothing after disposal", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/dispose-r3",
    normalize: normalizeNumber,
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  const id = store.applyOptimistic(
    "/api/dispose-r3",
    (d) => ({ n: d.n + 10 }),
    { id: "op-r3-dispose" },
  );
  assert.equal(id, "op-r3-dispose");
  assert.deepEqual(handle.snapshot().data, { n: 11 });

  const commit = store.commitMutation("op-r3-dispose");
  assert.equal(cf.requests.length, 2);
  assert.equal(cf.calls[1].signal.aborted, false);

  // Attach the rejection expectation before the read settles so the rejected
  // commit promise is always handled (the rejection only propagates after
  // the controlled read is settled below).
  const commitRejects = assert.rejects(
    commit,
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );

  const revisionAtDispose = handle.snapshot().revision;
  store.dispose();
  assert.equal(cf.calls[1].signal.aborted, true, "dispose aborts the commit read controller");
  assert.equal(clock.pendingTimers, 0, "dispose clears the poll timer");

  // A listener attached after disposal must never be called by the settling
  // cancelled commit or its promise chain.
  let postDisposeEmits = 0;
  store.subscribe(() => {
    postDisposeEmits += 1;
  });

  cf.reject(1, abortError());
  await commitRejects;
  await flush();
  await flush();

  const snapshot = handle.snapshot();
  assert.equal(snapshot.revision, revisionAtDispose, "no revision increment after disposal");
  assert.equal(snapshot.optimistic, true, "the optimistic record is untouched");
  assert.deepEqual(snapshot.data, { n: 11 });
  assert.equal(postDisposeEmits, 0, "zero listener emissions after dispose");

  // A commit started after disposal fails fast with AbortError and still
  // changes neither the overlay nor the revision.
  await assert.rejects(
    store.commitMutation("op-r3-dispose"),
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );
  assert.equal(postDisposeEmits, 0);
  assert.equal(handle.snapshot().revision, revisionAtDispose);
  assert.deepEqual(handle.snapshot().data, { n: 11 });

  release();
});

test("R3-4: a periodic max-age poll skips its tick while a fresh commit read is in flight", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/poll-guard-r3",
    normalize: normalizeNumber,
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  assert.equal(clock.pendingTimers, 1, "the 2 s fast poll is armed after the initial read");

  store.applyOptimistic("/api/poll-guard-r3", (d) => ({ n: d.n + 1 }), { id: "op-r3-poll" });
  const commit = store.commitMutation("op-r3-poll");
  assert.equal(cf.requests.length, 2, "the commit's fresh read is in flight");

  // Advance through the 2 s poll deadline while the commit read is pending.
  clock.advance(2_000);
  assert.equal(
    cf.requests.length,
    2,
    "the poll tick must skip instead of starting a max-age read that supersedes the commit",
  );
  assert.equal(clock.pendingTimers, 1, "the skipped tick reschedules the poll loop");

  // The commit read settles successfully and reconciles.
  cf.resolve(1, jsonOk({ n: 2 }, "e2"));
  await commit;
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(handle.snapshot().optimistic, false);

  // The rescheduled poll fires on its next deadline as a normal max-age read.
  clock.advance(2_000);
  assert.equal(cf.requests.length, 3);
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "max-age=1");
  cf.resolve(2, jsonOk({ n: 2 }, "e2"));
  await flush();

  release();
  store.dispose();
});

test("R3-5/P1-2: six invalidation frames during a fresh read coalesce to one trailing fresh read", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/burst-r3",
    normalize: normalizeNumber,
    topics: ["alerts"],
  });
  const release = handle.retain();

  // Call 0: the initial routine (max-age) read.
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  const seen: number[] = [];
  store.subscribe(() => {
    seen.push((handle.snapshot().data as { n: number } | null)?.n ?? -1);
  });

  // Call 1: a pending FRESH read standing in for the first invalidation.
  const first = handle.refresh({ fresh: true });
  assert.equal(cf.requests.length, 2);
  assert.equal(cf.calls[1].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[1].signal.aborted, false);

  // Six more invalidation frames while call 1 is in flight. Under P1-2 each
  // only sets the coalescing flag: zero new requests, zero aborted reads.
  for (let i = 0; i < 6; i += 1) store.invalidateTopics("alerts");
  assert.equal(cf.requests.length, 2, "the whole burst coalesces onto the pending fresh read");
  assert.equal(cf.calls[1].signal.aborted, false, "the in-flight fresh read is not cancelled");

  // Call 1 publishes; its finally microtask schedules exactly one trailing
  // fresh read (call 2).
  cf.resolve(1, jsonOk({ n: 2 }, "e2"));
  await first;
  await flush();
  await flush();

  assert.equal(cf.requests.length, 3, "exactly one trailing fresh read follows the burst");
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[2].signal.aborted, false);
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(handle.snapshot().etag, "e2");
  assert.deepEqual(seen, [2], "call 1's non-quiet fold publishes n=2 exactly once");

  // The trailing read converges to the latest server state.
  cf.resolve(2, jsonOk({ n: 3 }, "e3"));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 3 });
  assert.equal(handle.snapshot().etag, "e3");
  assert.deepEqual(seen, [2, 3]);

  // Settling the converging read must not spawn yet another trailing read.
  await flush();
  await flush();
  assert.equal(cf.requests.length, 3);

  release();
  store.dispose();
});

// ---------------------------------------------------------------------------
// Wave 6 Slice 1 / issue #484: bounded LRU eviction (item 1), last-claim
// controller abort, poll re-arm after a superseding refresh/commit (item 6)
// and AbortError semantics across sign-out wipes and disposal (item 6).
// ---------------------------------------------------------------------------

/** A fetch that must never be called by register-only LRU tests. */
const noFetch: FetchLike = () => {
  throw new Error("LRU test must not issue a fetch");
};

const identityNormalize = (raw: unknown): unknown => raw;

test("issue #484-1: maxEntries evicts the oldest refcount-zero non-pinned entry with Map insertion tie-break", () => {
  const clock = new ManualClock();
  const store = makeStore(clock, noFetch, { maxEntries: 3 });
  store.register({ url: "/api/a", normalize: identityNormalize, topics: ["ta"] });
  store.register({ url: "/api/b", normalize: identityNormalize, topics: ["tb"] });
  store.register({ url: "/api/c", normalize: identityNormalize, topics: ["tc"] });
  assert.equal(store.has("/api/a"), true);
  assert.equal(store.has("/api/c"), true);

  // The injected clock never moves, so every lastUsed is equal; Map
  // insertion order is the deterministic tie-break and /api/a is the victim.
  store.register({ url: "/api/d", normalize: identityNormalize, topics: ["td"] });
  assert.equal(store.has("/api/a"), false, "the oldest unretained entry is evicted");
  assert.equal(store.has("/api/b"), true);
  assert.equal(store.has("/api/c"), true);
  assert.equal(store.has("/api/d"), true);
  assert.deepEqual(store.urlsForTopic("ta"), [], "eviction removes topic-index membership");
  assert.deepEqual(store.urlsForTopic("tb"), ["/api/b"]);
  assert.deepEqual(store.urlsForTopic("tc"), ["/api/c"]);
  assert.deepEqual(store.urlsForTopic("td"), ["/api/d"]);
  store.dispose();
});

test("issue #484-1: LRU orders victims by injected lastUsed and never evicts pinned entries", () => {
  const clock = new ManualClock();
  const store = makeStore(clock, noFetch, { maxEntries: 2 });
  store.register({ url: "/api/old", normalize: identityNormalize });
  clock.advance(1_000);
  store.register({ url: "/api/mid", normalize: identityNormalize });
  clock.advance(1_000);
  store.register({ url: "/api/new", normalize: identityNormalize, pinned: true });
  // Size 3 > cap 2: /api/new is pinned; /api/old (lastUsed T0) is older
  // than /api/mid (T0+1000) and is reclaimed first.
  assert.equal(store.has("/api/old"), false);
  assert.equal(store.has("/api/mid"), true);
  assert.equal(store.has("/api/new"), true);
  store.dispose();

  // Cap 2 with one pinned singleton: register a retained-free x then y;
  // the equal-timestamp scan skips the pinned home and evicts x (first
  // eligible in insertion order), leaving y alongside the pinned entry.
  const pinnedClock = new ManualClock();
  const pinnedStore = makeStore(pinnedClock, noFetch, { maxEntries: 2 });
  pinnedStore.register({ url: "/api/home", normalize: identityNormalize, pinned: true });
  pinnedStore.register({ url: "/api/x", normalize: identityNormalize });
  pinnedStore.register({ url: "/api/y", normalize: identityNormalize });
  assert.equal(pinnedStore.has("/api/home"), true, "pinned Home survives pressure");
  assert.equal(pinnedStore.has("/api/x"), false, "first unpinned newcomer is the victim");
  assert.equal(pinnedStore.has("/api/y"), true);
  pinnedStore.dispose();
});

test("issue #484-1: releasing the last claim runs capacity and reclaims a protected-then-free entry", () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher, { maxEntries: 2 });
  const a = store.register<{ n: number }>({ url: "/api/a", normalize: normalizeNumber });
  const b = store.register<{ n: number }>({ url: "/api/b", normalize: normalizeNumber });
  const relA = a.retain();
  const relB = b.retain();
  assert.equal(cf.requests.length, 2);

  // A third, PINNED entry exceeds the cap while every entry is protected
  // (two claims + one pin): enforceCapacity finds no victim and keeps all.
  const pinned = store.register({ url: "/api/pinned", normalize: identityNormalize, pinned: true });
  assert.equal(store.has("/api/a"), true);
  assert.equal(store.has("/api/b"), true);
  assert.equal(store.has("/api/pinned"), true);

  // Releasing A drops its refcount to 0; release's capacity pass reclaims
  // A even though the cap was already exceeded at registration.
  relA();
  assert.equal(store.has("/api/a"), false, "release-triggered LRU reclaims the freed entry");
  assert.equal(store.has("/api/b"), true, "B is still claimed");
  assert.equal(store.has("/api/pinned"), true, "the pinned entry is safe");

  relB();
  assert.equal(pinned.url, "/api/pinned");
  store.dispose();
});

test("issue #484-1: the last release aborts every in-flight controller and clears the poll timer", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/release-abort",
    normalize: normalizeNumber,
    intervalMs: 1_000,
  });
  const release = handle.retain();
  assert.equal(cf.calls.length, 1);
  const signal = cf.calls[0].signal;
  assert.equal(signal.aborted, false);

  release();
  assert.equal(signal.aborted, true, "the last release aborts the in-flight read controller");
  assert.equal(clock.pendingTimers, 0, "no poll timer was armed while the first read was pending");

  // Settling the abandoned read afterwards must not arm a poll or resurrect
  // scheduling for the unclaimed entry.
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 0);
  assert.equal(store.has("/api/release-abort"), true, "the unbounded store keeps the slot until eviction/reset");
  store.dispose();
});

test("issue #484-6: a refresh superseding a fired poll re-arms the poll loop when it settles", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/rearm-refresh",
    normalize: normalizeNumber,
    intervalMs: 2_000,
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 1, "the initial read arms the 2 s poll");

  // Fire the poll tick: its routine max-age read (call 1) is in flight and
  // the timer slot has been cleared.
  clock.advance(2_000);
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].request.headers["Cache-Control"], "max-age=1");
  assert.equal(clock.pendingTimers, 0);

  // A direct (non-fresh) refresh supersedes the poll read (call 2) and
  // aborts call 1's controller.
  const refreshed = handle.refresh();
  assert.equal(cf.calls.length, 3);
  assert.equal(cf.calls[1].signal.aborted, true);
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "max-age=1");

  cf.resolve(2, jsonOk({ n: 2 }, "e2"));
  await refreshed;
  await flush();

  assert.equal(clock.pendingTimers, 1, "the superseding refresh's settlement re-arms the poll");

  // The re-armed loop fires on its cadence as an ordinary max-age poll.
  clock.advance(2_000);
  assert.equal(cf.calls.length, 4);
  assert.equal(cf.calls[3].request.headers["Cache-Control"], "max-age=1");

  // Settle the two superseded/old reads so no controlled deferred lingers.
  cf.reject(1, abortError());
  await flush();
  cf.resolve(3, jsonOk({ n: 2 }, "e2"));
  await flush();
  await flush();

  release();
  store.dispose();
});

test("issue #484-6: commitMutation superseding a fired poll re-arms the loop after reconciliation", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/rearm-commit",
    normalize: normalizeNumber,
    intervalMs: 2_000,
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  await flush();

  store.applyOptimistic("/api/rearm-commit", (data) => ({ n: data.n + 10 }), { id: "op-rearm" });

  // The armed poll fires and starts its routine read (call 1).
  clock.advance(2_000);
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].request.headers["Cache-Control"], "max-age=1");

  // The commit's fresh reconciliation (call 2) supersedes the poll.
  const commit = store.commitMutation("op-rearm");
  assert.equal(cf.calls.length, 3);
  assert.equal(cf.calls[2].request.headers["Cache-Control"], "no-cache");
  assert.equal(cf.calls[1].signal.aborted, true);

  cf.resolve(2, jsonOk({ n: 100 }, "e2"));
  await commit;
  await flush();

  assert.deepEqual(handle.snapshot().serverData, { n: 100 });
  assert.equal(handle.snapshot().optimistic, false, "the reconciled overlay is removed");
  assert.equal(clock.pendingTimers, 1, "the commit settlement re-arms the poll loop");

  clock.advance(2_000);
  assert.equal(cf.calls.length, 4);
  assert.equal(cf.calls[3].request.headers["Cache-Control"], "max-age=1");

  cf.reject(1, abortError());
  await flush();
  cf.resolve(3, jsonOk({ n: 100 }, "e2"));
  await flush();
  await flush();

  release();
  store.dispose();
});

test("issue #484-6: commit for a missing or just-wiped id rejects AbortError after sign-out suspend or dispose", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/wipe-commit", normalize: normalizeNumber });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  const id = store.applyOptimistic("/api/wipe-commit", (data) => ({ n: data.n + 1 }), {
    id: "op-wipe",
  });
  assert.equal(id, "op-wipe");

  // While alive, an unknown id is the loud plain Error (caller bug).
  await assert.rejects(store.commitMutation("never-existed"), /unknown optimistic mutation/);

  // The sign-out wipe drops the mutation index and suspends the store:
  // both the just-wiped id and a missing id reject with AbortError, which
  // the sign-out cleanup treats as an expected aborted operation.
  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  const isAbort = (error: unknown): boolean =>
    error instanceof DOMException && error.name === "AbortError";
  await assert.rejects(store.commitMutation("op-wipe"), isAbort);
  await assert.rejects(store.commitMutation("never-existed"), isAbort);

  // Disposal after a fresh store maps missing commits to AbortError too.
  const disposedStore = makeStore(new ManualClock(), new ControlledFetch().fetcher);
  disposedStore.dispose();
  await assert.rejects(disposedStore.commitMutation("anything"), isAbort);

  release();
  store.dispose();
});

test("issue #484-6: a commit read settling ok as the sign-out wipe engages rejects AbortError and never repopulates", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/wipe-ok", normalize: normalizeNumber });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  store.applyOptimistic("/api/wipe-ok", (data) => ({ n: data.n + 10 }), { id: "op-race" });

  const commit = store.commitMutation("op-race");
  assert.equal(cf.calls.length, 2);
  const commitRejects = assert.rejects(
    commit,
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );

  // The wipe engages while the commit read is in flight and aborts it.
  store.resetData({ revalidate: false });
  assert.equal(cf.calls[1].signal.aborted, true);

  // The controlled fetch ignores the abort and settles 200 with fresh truth;
  // the epoch/suspension guards must turn this into an AbortError rejection
  // and must NOT fold the answer back into the wiped snapshot.
  cf.resolve(1, jsonOk({ n: 999 }, "e9"));
  await commitRejects;
  await flush();
  await flush();

  assert.equal(store.isSuspended, true);
  assert.equal(handle.snapshot().data, null, "the ok settlement after suspension must not fold/repopulate");
  assert.equal(handle.snapshot().serverData, null);
  assert.equal(handle.snapshot().optimistic, false);
  assert.equal(cf.calls.length, 2, "no hand-off read starts while suspended");

  release();
  store.dispose();
});

// ---------------------------------------------------------------------------
// Wave 6 Slice 2 — A1: register-capacity self-eviction race.
// ---------------------------------------------------------------------------

test("Wave 6 Slice 2 A1: a brand-new entry at cap survives its own register sweep and its immediate retain", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({ ok: true }));
  const store = makeStore(clock, sf.fetcher, { maxEntries: 3 });

  // Fill the cap with three OLDER entries that are all protected: two pinned
  // and one held by a consumer (the exact state in which the unprotected
  // registering key used to be the sole eligible LRU victim).
  store.register({ url: "/api/pinned-a", normalize: normalizeNumber, pinned: true });
  store.register({ url: "/api/pinned-b", normalize: normalizeNumber, pinned: true });
  store.register<{ n: number }>({ url: "/api/retained-a", normalize: normalizeNumber });
  const releaseRetained = store.retain("/api/retained-a");
  await flush();

  const handle = store.register<{ ok: boolean }>({
    key: "poll-new-key",
    load: async () => ({ ok: true }),
  });

  assert.ok(store.has("poll-new-key"), "the registering key is protected from THIS capacity sweep");
  // The hook's useEffect retain runs immediately after render; before the A1
  // fix this threw "unregistered resource" because the register sweep had
  // evicted the new key itself.
  const releaseNew = handle.retain();
  assert.ok(store.has("poll-new-key"));
  await flush();
  assert.deepEqual(handle.snapshot().data, { ok: true });

  releaseNew();
  releaseRetained();
  store.dispose();
});

test("Wave 6 Slice 2 A1: the protected registering key still allows normal LRU reclaim of older idle entries", () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({}));
  const store = makeStore(clock, sf.fetcher, { maxEntries: 2 });

  store.register({ key: "old-a", load: async () => "a" });
  store.register({ key: "old-b", load: async () => "b" });
  // Equal injected timestamps: Map insertion order makes old-a the victim.
  store.register({ key: "new-c", load: async () => "c" });

  assert.equal(store.has("old-a"), false, "the oldest refcount-zero entry is reclaimed");
  assert.equal(store.has("old-b"), true);
  assert.equal(store.has("new-c"), true, "the registering key survives");
});

// ---------------------------------------------------------------------------
// Wave 6 Slice 2 — A2: terminal release makes the injected fail callback and
// commit replacement reads stop.
// ---------------------------------------------------------------------------

test("Wave 6 Slice 2 A2: the injected fail builder runs while current and is suppressed after the last release", async () => {
  const clock = new ManualClock();
  const failCalls: Array<[number, string]> = [];
  const failSpy = (status: number, detail: string): Error => {
    failCalls.push([status, detail]);
    return new Error(`built ${status}`);
  };
  let captured: ResourceReadOptions | null = null;
  const hangingReader: ResourceReader = {
    read: async (_url, _normalize, options) => {
      captured = options;
      return await new Promise<unknown>(() => {});
    },
    etagOf: () => null,
  };
  const store = new ResourceStore<unknown, string>({
    reader: hangingReader,
    fail: failSpy,
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });

  store.register({ url: "/api/a2-fail", normalize: (raw) => raw });
  const release = store.retain("/api/a2-fail");
  await flush();
  assert.ok(captured, "the URL read received its ResourceReadOptions");

  // Positive control: while retained and current, `fail` builds through the
  // injected builder (the app's 401 unauthorized sync path).
  const built = captured!.fail(503, "busy");
  assert.equal(built.message, "built 503");
  assert.deepEqual(failCalls, [[503, "busy"]]);

  // Terminal release: the read is no longer current (refcount 0). The guard
  // throws AbortError and the app-side fail builder must NOT run — this is
  // what prevents a released poll's late HTTP failure from triggering the
  // 401 auth sync or other app side effects.
  release();
  assert.throws(
    () => captured!.fail(401, "unauthorized"),
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );
  assert.deepEqual(failCalls, [[503, "busy"]], "no post-release fail side effect");

  store.dispose();
});

test("Wave 6 Slice 2 A2: commitMutation with no consumer rejects AbortError and launches no replacement read", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({ url: "/api/a2-commit", normalize: normalizeNumber });
  const release = handle.retain();

  // First read settles server truth so an optimistic overlay is allowed.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, jsonOk({ n: 1 }, "e1"));
  await flush();
  await flush();
  assert.equal(handle.snapshot().data?.n, 1);

  const id = store.applyOptimistic("/api/a2-commit", (data) => ({ n: data.n + 10 }));
  assert.equal(handle.snapshot().optimistic, true);

  // The commit's fresh reconciliation read is in flight (call index 1).
  const commit = store.commitMutation(id);
  await flush();
  assert.equal(cf.calls.length, 2, "commit starts exactly one fresh read");
  assert.equal(cf.calls[1].signal.aborted, false);

  // The last consumer releases mid-reconciliation: the entry is terminal.
  release();
  assert.equal(cf.calls[1].signal.aborted, true);

  // Settle the abandoned read as an abort; the commit must reject AbortError
  // and must not join-and-loop into a replacement read.
  cf.reject(1, new DOMException("aborted", "AbortError"));
  await assert.rejects(
    commit,
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );
  await flush();
  await flush();
  assert.equal(cf.calls.length, 2, "no replacement read after the terminal release");

  // The overlay record survives the release; a later commit with nobody held
  // hits the refcount guard at start and issues no fetch at all.
  const secondCommit = store.commitMutation(id);
  await assert.rejects(
    secondCommit,
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );
  assert.equal(cf.calls.length, 2, "the start guard launches no read");

  store.dispose();
});

// ---------------------------------------------------------------------------
// Wave 6 Slice 2 — B1: strict ResourceSpec union for custom loaders shares
// the whole kernel lifecycle.
// ---------------------------------------------------------------------------

test("Wave 6 Slice 2 B1: a custom-loader spec folds through the shared lifecycle and fresh-marks reads", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({}));
  let markerCalls = 0;
  const markFreshSpy = (signal: AbortSignal): AbortSignal => {
    markerCalls += 1;
    return signal;
  };
  const store = makeStore(clock, sf.fetcher, { markFresh: markFreshSpy });

  const signals: AbortSignal[] = [];
  let loadCalls = 0;
  const handle = store.register<{ value: string }>({
    key: "custom-lifecycle",
    load: async (signal) => {
      loadCalls += 1;
      signals.push(signal);
      return { value: `answer-${loadCalls}` };
    },
    topics: ["missions"],
    intervalMs: 10_000,
    liveIntervalMs: 40_000,
  });

  const release = handle.retain();
  assert.equal(loadCalls, 1);
  assert.equal(markerCalls, 0, "the initial retain read is a normal backstop read");
  await flush();
  assert.equal(handle.snapshot().data?.value, "answer-1");
  assert.equal(handle.snapshot().serverData?.value, "answer-1");
  assert.equal(handle.snapshot().status, "ready");
  assert.deepEqual(store.urlsForTopic("missions"), ["custom-lifecycle"]);

  // A direct fresh refresh wraps its signal through the injected marker.
  const refreshed = await handle.refresh({ fresh: true });
  assert.equal(refreshed.value, "answer-2");
  assert.equal(markerCalls, 1);
  assert.equal(signals.length, 2);
  assert.equal(signals[1].aborted, false);

  release();
  store.dispose();
});

test("Wave 6 Slice 2 B1: the load-form initial thunk paints once as a non-server seed and resetData clears it", async () => {
  const clock = new ManualClock();
  const sf = new ScriptedFetch(() => jsonOk({}));
  const store = makeStore(clock, sf.fetcher);
  let thunkCalls = 0;
  const thunk = (): string => {
    thunkCalls += 1;
    return `seed-${thunkCalls}`;
  };
  const handle = store.register<string>({
    key: "hydrate-key",
    load: async () => "server-answer",
    initial: thunk,
  });

  const snap = handle.snapshot();
  assert.equal(snap.data, "seed-1", "the thunk paints immediately");
  assert.equal(snap.serverData, null, "a paint seed is not reconciled server truth");
  assert.equal(snap.status, "idle");
  assert.equal(snap.revision, 0, "registration itself publishes no bump");

  // A render-phase re-register with a fresh thunk/loader must not re-run it.
  store.register<string>({
    key: "hydrate-key",
    load: async () => "server-answer-2",
    initial: thunk,
  });
  assert.equal(thunkCalls, 1);
  assert.equal(handle.snapshot().data, "seed-1");

  // A real sign-out wipe rebuilds the snapshot without the paint seed.
  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(handle.snapshot().data, null);
  assert.equal(handle.snapshot().serverData, null);

  // A first registration while suspended never evaluates the hydration thunk.
  const store2 = makeStore(new ManualClock(), new ScriptedFetch(() => jsonOk({})).fetcher);
  store2.resetData({ revalidate: false });
  let suspendedThunkCalls = 0;
  store2.register<string>({
    key: "suspended-key",
    load: async () => "x",
    initial: () => {
      suspendedThunkCalls += 1;
      return "seed";
    },
  });
  assert.equal(suspendedThunkCalls, 0);
  assert.equal(store2.getSnapshot<string>("suspended-key").data, null);

  store.dispose();
  store2.dispose();
});

test("Wave 6 Slice 2 B1: releasing the last claim aborts a custom loader's signal", async () => {
  const clock = new ManualClock();
  const store = makeStore(clock, new ScriptedFetch(() => jsonOk({})).fetcher);
  let signal: AbortSignal | null = null;
  const handle = store.register<string>({
    key: "abort-custom",
    load: (sig) => {
      signal = sig;
      return new Promise<string>(() => {});
    },
  });

  const release = handle.retain();
  await flush();
  assert.ok(signal);
  assert.equal(signal!.aborted, false);
  release();
  assert.equal(signal!.aborted, true);

  store.dispose();
});

test("Wave 6 Slice 2 B1: re-register reconciles topics and re-arms changed cadence without resetting data", async () => {
  const clock = new ManualClock();
  let loadCalls = 0;
  const store = makeStore(clock, new ScriptedFetch(() => jsonOk({})).fetcher);
  const handle = store.register<{ n: number }>({
    key: "cadence-key",
    load: async () => {
      loadCalls += 1;
      return { n: loadCalls };
    },
    topics: ["missions"],
    intervalMs: 10_000,
    liveIntervalMs: 40_000,
  });

  const release = handle.retain();
  await flush();
  assert.equal(loadCalls, 1);
  assert.equal(handle.snapshot().data?.n, 1);
  const revisionAfterRead = handle.snapshot().revision;
  assert.equal(revisionAfterRead, 2, "loading bump plus the fold bump");
  assert.equal(clock.pendingTimers, 1, "the backstop poll is armed at 10s (SSE down)");

  // Render-phase re-register with new topic tags and cadence for the same key.
  store.register<{ n: number }>({
    key: "cadence-key",
    load: async () => {
      loadCalls += 1;
      return { n: 999 };
    },
    topics: ["nodes"],
    intervalMs: 5_000,
    liveIntervalMs: 20_000,
  });

  assert.deepEqual(store.urlsForTopic("missions"), [], "the dropped topic tag is removed from the index");
  assert.deepEqual(store.urlsForTopic("nodes"), ["cadence-key"], "the new topic tag is indexed");
  assert.equal(loadCalls, 1, "a live spec update starts no read");
  assert.equal(handle.snapshot().revision, revisionAfterRead, "no snapshot bump on a live update");
  assert.equal(handle.snapshot().data?.n, 1, "the current data is untouched");
  assert.equal(clock.pendingTimers, 1, "the old timer was cleared and the new cadence armed");

  release();
  store.dispose();
});

// ---------------------------------------------------------------------------
// PR #506 Round 2 — kernel regressions for the Codex R1 surgical pass:
//   P1-4  750 ms invalidation gap throttle + hidden-tab silence/burst collapse
//   P2-1  unretained direct refresh works; a read launched retained goes
//         terminal when the final claim releases; a later refresh recovers
//   P1-3  a commit joined to a replacement ok fold whose subscriber releases
//         the last claim inside the publication rejects AbortError and keeps
//         the overlay (the extended ok-branch refcount guard).
// ---------------------------------------------------------------------------

/** A custom loader whose every call returns a deferred controlled FIFO by
 * the test; the deferred promise is not tied to the signal, mirroring a
 * fetch whose answer arrives after an abort was requested. */
function deferredLoad<T>(): {
  readonly calls: Array<{ signal: AbortSignal }>;
  load: (signal: AbortSignal) => Promise<T>;
  resolveNext: (value: T) => void;
  rejectNext: (error: unknown) => void;
} {
  const calls: Array<{ signal: AbortSignal }> = [];
  const queue: Array<{ resolve: (value: T) => void; reject: (error: unknown) => void }> = [];
  return {
    calls,
    load(signal) {
      calls.push({ signal });
      return new Promise<T>((resolve, reject) => {
        queue.push({ resolve, reject });
      });
    },
    resolveNext(value) {
      queue.shift()?.resolve(value);
    },
    rejectNext(error) {
      queue.shift()?.reject(error);
    },
  };
}

const isAbortErrorPred = (error: unknown): boolean =>
  error instanceof DOMException && error.name === "AbortError";

test("R2 P1-4: five invalidation frames at one instant collapse to one immediate read and one gap-boundary trailing read", async () => {
  const clock = new ManualClock();
  const loader = deferredLoad<{ ok: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    minInvalidationGapMs: 750,
  });
  store.register<{ ok: number }>({
    key: "gap-burst",
    load: loader.load,
    topics: ["gap-topic"],
    intervalMs: 60_000,
  });
  const release = store.retain("gap-burst");
  assert.equal(loader.calls.length, 1, "the retain kick starts the first read");

  loader.resolveNext({ ok: 1 });
  await flush();
  await flush();
  assert.deepEqual(store.getSnapshot<{ ok: number }>("gap-burst").data, { ok: 1 });
  assert.equal(clock.pendingTimers, 1, "the 60 s backstop poll is armed after the first fold");

  // Move past the initial read but stay far inside every cadence boundary.
  clock.advance(1_000);
  for (let frame = 0; frame < 5; frame += 1) store.invalidateTopics("gap-topic");

  assert.equal(loader.calls.length, 2, "the first frame fires one fresh invalidation read");
  assert.equal(
    clock.pendingTimers,
    1,
    "the in-flight fresh read coalesces the burst; only the 60 s poll timer exists",
  );

  // The immediate invalidation read settles: the coalesced trailing read is
  // routed through the gap throttle and arms exactly one 750 ms timer.
  loader.resolveNext({ ok: 2 });
  await flush();
  await flush();
  assert.equal(loader.calls.length, 2, "the trailing read waits for the gap boundary");
  assert.equal(
    clock.pendingTimers,
    2,
    "the 60 s poll plus the single armed 750 ms gap timer",
  );

  // At the gap boundary exactly one trailing read fires; the five frames
  // never produced five reads and the coalescing flag is consumed.
  clock.advance(750);
  assert.equal(loader.calls.length, 3, "the gap timer fires exactly one trailing fresh read");

  loader.resolveNext({ ok: 3 });
  await flush();
  await flush();
  assert.deepEqual(store.getSnapshot<{ ok: number }>("gap-burst").data, { ok: 3 });

  release();
  store.dispose();
});

test("R2 P1-4: a hidden entry ignores invalidation frames and the gap clock; visibility return issues the single recovery read", async () => {
  const clock = new ManualClock();
  const loader = deferredLoad<{ ok: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    minInvalidationGapMs: 750,
  });
  store.register<{ ok: number }>({
    key: "hidden-gap",
    load: loader.load,
    topics: ["h-topic"],
    intervalMs: 60_000,
    hiddenIntervalMs: 60_000,
  });
  const release = store.retain("hidden-gap");
  assert.equal(loader.calls.length, 1);
  loader.resolveNext({ ok: 1 });
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 1, "visible 60 s poll armed");

  // Hiding reschedules the slow cadence (still 60 s in this spec).
  store.setVisibility(false);
  assert.equal(clock.pendingTimers, 1, "the hidden slow poll replaces the visible poll");

  // A whole burst of SSE frames while hidden is silent: no read, no gap timer.
  for (let frame = 0; frame < 5; frame += 1) store.invalidateTopics(["h-topic"]);
  assert.equal(loader.calls.length, 1, "hidden invalidation frames start no read");
  assert.equal(clock.pendingTimers, 1, "no gap timer is armed while hidden");

  // Advancing well past the 750 ms gap changes nothing while hidden.
  clock.advance(750);
  assert.equal(loader.calls.length, 1);

  // Returning visible is the single fresh recovery read (it clears the slow
  // poll and kicks immediately, independent of the gap throttle).
  store.setVisibility(true);
  assert.equal(loader.calls.length, 2, "visibility return starts one recovery read");
  loader.resolveNext({ ok: 2 });
  await flush();
  await flush();
  assert.deepEqual(store.getSnapshot<{ ok: number }>("hidden-gap").data, { ok: 2 });

  release();
  store.dispose();
});

test("R2 P2-1: a direct refresh on an unretained custom-load entry works with a reader-less store and arms no poll", async () => {
  const clock = new ManualClock();
  let calls = 0;
  const store = new ResourceStore<{ n: number }, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  store.register<{ n: number }>({
    key: "standalone-load",
    load: async () => {
      calls += 1;
      return { n: calls };
    },
  });
  assert.equal(calls, 0, "registration alone starts no read");

  const first = await store.refresh<{ n: number }>("standalone-load", { fresh: true });
  assert.deepEqual(first, { n: 1 });
  const snap1 = store.getSnapshot<{ n: number }>("standalone-load");
  assert.equal(snap1.status, "ready");
  assert.deepEqual(snap1.data, { n: 1 });
  assert.equal(snap1.revision, 1, "the direct read's fold is the only bump (no loading kick)");
  assert.equal(clock.pendingTimers, 0, "an unretained refresh must not arm the poll loop");

  const second = await store.refresh<{ n: number }>("standalone-load");
  assert.deepEqual(second, { n: 2 });
  assert.equal(calls, 2);
  assert.deepEqual(store.getSnapshot<{ n: number }>("standalone-load").data, { n: 2 });
  assert.equal(clock.pendingTimers, 0);

  store.dispose();
});

test("R2 P2-1: a load settling after the final retain release is terminal; a later unretained refresh still reconciles", async () => {
  const clock = new ManualClock();
  const loader = deferredLoad<{ v: number }>();
  const store = new ResourceStore<{ v: number }, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  store.register<{ v: number }>({
    key: "ret-terminal",
    load: loader.load,
    intervalMs: 60_000,
  });
  const release = store.retain("ret-terminal");
  assert.equal(loader.calls.length, 1);

  // The last claim releases while the read is in flight: the controller is
  // aborted and the read is now terminal by the startedRetained clause.
  release();
  assert.equal(loader.calls[0].signal.aborted, true);

  // An abort-ignoring loader settles 200 with fresh truth anyway. The
  // refcount currentness clause must suppress the fold entirely.
  loader.resolveNext({ v: 1 });
  await flush();
  await flush();
  const late = store.getSnapshot<{ v: number }>("ret-terminal");
  assert.equal(late.data, null, "the late fold after final release must not paint");
  assert.equal(late.serverData, null);
  assert.equal(late.status, "loading", "the retain loading bump remains the last publication");

  // A direct refresh with no consumer launches a read whose
  // startedRetained=false clause keeps it current at refcount 0.
  const refreshed = store.refresh<{ v: number }>("ret-terminal");
  assert.equal(loader.calls.length, 2, "the unretained refresh starts its own read");
  loader.resolveNext({ v: 2 });
  assert.deepEqual(await refreshed, { v: 2 });

  const recovered = store.getSnapshot<{ v: number }>("ret-terminal");
  assert.equal(recovered.status, "ready");
  assert.deepEqual(recovered.data, { v: 2 });
  assert.deepEqual(recovered.serverData, { v: 2 });
  assert.equal(clock.pendingTimers, 0, "the unretained refresh leaves no poll timer");

  store.dispose();
});

test("R2 P1-3: a commit joined to an ok fold whose subscriber releases the last claim rejects AbortError and keeps the overlay", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(clock, cf.fetcher);
  const handle = store.register<{ n: number }>({
    url: "/api/mut-race",
    normalize: normalizeNumber,
    topics: ["race"],
  });
  const release = handle.retain();
  cf.resolve(0, jsonOk({ n: 1 }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  const mutId = store.applyOptimistic(
    "/api/mut-race",
    (data) => ({ n: data.n + 100 }),
    { id: "op-r2-p1-3" },
  );
  assert.equal(handle.snapshot().optimistic, true);
  assert.deepEqual(handle.snapshot().data, { n: 101 });

  // Call 1: the commit's quiet fresh reconciliation read. Attach the
  // rejection handler before any settlement (the race rejects later).
  const commitP = store.commitMutation(mutId);
  assert.equal(cf.requests.length, 2);
  const commitRejects = assert.rejects(commitP, isAbortErrorPred);

  // Call 2: a deterministic superseding fresh read (the R3-1 hand-off
  // pattern; topic invalidation during a fresh read would only coalesce).
  const replacement = handle.refresh({ fresh: true });
  replacement.catch(() => undefined);
  assert.equal(cf.requests.length, 3);
  assert.equal(cf.calls[1].signal.aborted, true, "the commit read is aborted by the replacement");

  // Settle the stale commit read as a 200 after abort: Validated's
  // post-fetch currentness guard turns it into AbortError, the kernel folds
  // it as superseded, and the commit joins the replacement active read.
  cf.resolve(1, jsonOk({ n: 1 }));
  await flush();
  await flush();

  // Install the release inside the replacement's ok publication: when the
  // fresh server truth {n:2} folds, the last consumer releases exactly in
  // the settlement window the extended ok-branch guard closes.
  let releasedDuringBump = false;
  const unsub = store.subscribe(() => {
    const snap = handle.snapshot();
    if (
      !releasedDuringBump &&
      snap.serverData !== null &&
      (snap.serverData as { n: number }).n === 2
    ) {
      releasedDuringBump = true;
      release();
    }
  });

  cf.resolve(2, jsonOk({ n: 2 }));
  await commitRejects;
  await flush();
  await flush();

  assert.equal(releasedDuringBump, true, "the final release ran during the ok fold");
  const snap = handle.snapshot();
  assert.equal(snap.optimistic, true, "the commit guard must not remove the surviving overlay record");
  assert.deepEqual(snap.data, { n: 102 }, "the overlay recomposes over the fresh server answer {n:2}");
  assert.deepEqual(snap.serverData, { n: 2 });

  // The captured record survived the terminal ok guard, so a same-id commit
  // now fails fast at the refcount gate with NO new read.
  await assert.rejects(() => store.commitMutation(mutId), isAbortErrorPred);
  assert.equal(cf.requests.length, 3, "the refcount-gated retry launches no read");

  unsub();
  store.dispose();
});

// ---------------------------------------------------------------------------
// PR #506 Round 3 — Codex R2 High-CR P1 closures (R2-2 claim epoch,
// R2-4 gap-timer re-route, R2-6 active-read slot-first).
// ---------------------------------------------------------------------------

/** A custom loader with one controllable deferred per call AND the exact
 *  promise each call returned, so a test can attach settlement reactions
 *  after the store's own await reactions are chained (deterministic
 *  reaction-order teeth for the commit settlement window). */
function gatedLoader<T>(): {
  readonly calls: Array<{ signal: AbortSignal; promise: Promise<T> }>;
  load: (signal: AbortSignal) => Promise<T>;
  resolve: (index: number, value: T) => void;
  reject: (index: number, error: unknown) => void;
} {
  const calls: Array<{ signal: AbortSignal; promise: Promise<T> }> = [];
  const resolvers: Array<(value: T) => void> = [];
  const rejecters: Array<(error: unknown) => void> = [];
  return {
    calls,
    load(signal) {
      let resolve!: (value: T) => void;
      let reject!: (error: unknown) => void;
      const promise = new Promise<T>((res, rej) => {
        resolve = res;
        reject = rej;
      });
      resolvers.push(resolve);
      rejecters.push(reject);
      calls.push({ signal, promise });
      return promise;
    },
    resolve(index, value) {
      resolvers[index]?.(value);
    },
    reject(index, error) {
      rejecters[index]?.(error);
    },
  };
}

test("R3 R2-2(1): final release between a quiet-read rejection and the commit catch rejects AbortError with no bump or error publish", async () => {
  const clock = new ManualClock();
  const loader = gatedLoader<{ n: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  store.register<{ n: number }>({
    key: "r3-commit-catch-release",
    load: loader.load,
    intervalMs: 60_000,
  });
  const release = store.retain("r3-commit-catch-release");
  assert.equal(loader.calls.length, 1, "the retain kick starts the mount read");

  loader.resolve(0, { n: 1 });
  await flush();
  await flush();
  assert.deepEqual(
    store.getSnapshot<{ n: number }>("r3-commit-catch-release").data,
    { n: 1 },
  );

  const mutId = store.applyOptimistic(
    "r3-commit-catch-release",
    (data) => ({ n: data.n + 100 }),
    { id: "r3-r2-2-1" },
  );
  const revisionAtCommit = store
    .getSnapshot<{ n: number }>("r3-commit-catch-release")
    .revision;
  let notifications = 0;
  const unsubscribe = store.subscribe(() => {
    notifications += 1;
  });

  const commitP = store.commitMutation(mutId);
  assert.equal(loader.calls.length, 2, "the commit starts its quiet fresh read");
  // Attach the final-release reaction to the quiet loader promise AFTER
  // commitMutation chained the read IIFE's await reaction (the async commit
  // runs synchronously up to its await). Reaction order on the loader
  // promise is therefore: IIFE catch/fold -> this release -> the commit
  // catch's terminal guard.
  loader.calls[1].promise.catch(() => {
    release();
  });

  loader.reject(1, new Error("r3 quiet read boom"));
  await assert.rejects(commitP, isAbortErrorPred);
  await flush();
  await flush();

  assert.equal(
    notifications,
    0,
    "the terminal catch must not bump/publish the suppressed quiet-read error",
  );
  const snap = store.getSnapshot<{ n: number }>("r3-commit-catch-release");
  assert.equal(snap.revision, revisionAtCommit, "no revision bump in the terminal catch");
  assert.equal(snap.error, null, "the unpublished quiet error never reaches the snapshot");
  assert.equal(snap.optimistic, true, "the optimistic overlay record survives");
  assert.deepEqual(snap.data, { n: 101 }, "the last published composition stays the overlay paint");

  // The captured record is still indexed: a retry now hits the refcount gate
  // (the claim was released) and launches no read.
  await assert.rejects(() => store.commitMutation(mutId), isAbortErrorPred);
  assert.equal(loader.calls.length, 2, "the refcount-gated retry launches no read");

  unsubscribe();
  store.dispose();
});

test("R3 R2-2(2): a final release plus immediate re-retain in the ok settlement window still aborts the commit and keeps the overlay", async () => {
  const clock = new ManualClock();
  const loader = gatedLoader<{ n: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  store.register<{ n: number }>({
    key: "r3-commit-reretain",
    load: loader.load,
    intervalMs: 60_000,
  });
  const releaseA = store.retain("r3-commit-reretain");
  assert.equal(loader.calls.length, 1, "the retain kick starts the mount read");

  loader.resolve(0, { n: 1 });
  await flush();
  await flush();
  assert.deepEqual(
    store.getSnapshot<{ n: number }>("r3-commit-reretain").data,
    { n: 1 },
  );

  const mutId = store.applyOptimistic(
    "r3-commit-reretain",
    (data) => ({ n: data.n + 100 }),
    { id: "r3-r2-2-2" },
  );
  assert.deepEqual(
    store.getSnapshot<{ n: number }>("r3-commit-reretain").data,
    { n: 101 },
    "the optimistic overlay paints over the mount answer",
  );

  const commitP = store.commitMutation(mutId);
  assert.equal(loader.calls.length, 2, "the commit starts its quiet fresh read");
  let releaseB: (() => void) | null = null;
  // Reaction order on the quiet read promise: the IIFE ok fold runs first
  // (folding server truth {n:2} into the entry but, being quiet, publishing
  // nothing), then this reaction releases claim A and immediately
  // re-retains (claim B: refcount restored to 1, claimEpoch advanced). The
  // commit's ok-branch guard runs after both.
  loader.calls[1].promise.then(() => {
    releaseA();
    releaseB = store.retain("r3-commit-reretain");
  });

  loader.resolve(1, { n: 2 });
  await assert.rejects(commitP, isAbortErrorPred);
  await flush();
  await flush();

  const snap = store.getSnapshot<{ n: number }>("r3-commit-reretain");
  assert.equal(
    snap.optimistic,
    true,
    "the claim-epoch guard must abort before removing the overlay record",
  );
  assert.deepEqual(
    snap.data,
    { n: 101 },
    "no reconciled publish replaces the optimistic composition",
  );

  // The overlay record is still pending: explicit rollback removes it and
  // the resulting bump recomposes over the server truth the quiet ok fold
  // recorded ({n:2}) — proving both the fold and the surviving overlay.
  store.rollbackMutation(mutId);
  const afterRollback = store.getSnapshot<{ n: number }>("r3-commit-reretain");
  assert.equal(afterRollback.optimistic, false);
  assert.deepEqual(afterRollback.data, { n: 2 });
  assert.deepEqual(afterRollback.serverData, { n: 2 });

  releaseB?.();
  store.dispose();
});

test("R3 R2-4: the gap timer callback re-routes through invalidateEntry; an overdue stale callback after a boundary frame duplicates no read", async () => {
  const clock = new ManualClock();
  const loader = deferredLoad<{ n: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    minInvalidationGapMs: 750,
  });
  store.register<{ n: number }>({
    key: "r3-gap-reroute",
    load: loader.load,
    topics: ["r3-gap-topic"],
    intervalMs: 60_000,
  });
  const release = store.retain("r3-gap-reroute");
  assert.equal(loader.calls.length, 1, "the retain kick starts the mount read");

  loader.resolveNext({ n: 1 });
  await flush();
  await flush();
  assert.deepEqual(
    store.getSnapshot<{ n: number }>("r3-gap-reroute").data,
    { n: 1 },
  );
  assert.equal(clock.pendingTimers, 1, "the 60 s backstop poll is armed after the first fold");

  // t=1000: the first invalidation frame has no prior gap stamp and fires an
  // immediate fresh read; lastInvalidationAt is stamped at T0+1000.
  clock.advance(1_000);
  store.invalidateTopics("r3-gap-topic");
  assert.equal(loader.calls.length, 2, "the first frame fires one immediate read");

  // Settle that read, then send a frame at the same instant: elapsed 0 <
  // 750 so it arms the single trailing gap timer due at T0+1750.
  loader.resolveNext({ n: 2 });
  await flush();
  await flush();
  store.invalidateTopics("r3-gap-topic");
  assert.equal(loader.calls.length, 2, "the in-gap frame arms a timer and starts no read");
  const timersMap = (
    clock as unknown as {
      timers: Map<number, { id: number; cb: () => void; at: number }>;
    }
  ).timers;
  const gapTimer = [...timersMap.values()].find((timer) => timer.at === T0 + 1_750);
  assert.ok(gapTimer, "the trailing 750 ms gap timer is armed at t=1750");
  const staleGapCallback = gapTimer!.cb;
  assert.equal(clock.pendingTimers, 2, "the 60 s poll plus the armed gap timer");

  // At t=750 after the stamp (clock T0+1750) a NEW frame arrives exactly at
  // the gap boundary: elapsed === 750 is not `< gap`, so it fires one
  // immediate read and fireInvalidation clears the armed trailing timer.
  clock.now = T0 + 1_750;
  store.invalidateTopics("r3-gap-topic");
  assert.equal(loader.calls.length, 3, "the boundary frame fires exactly one read at t=750");
  assert.equal(
    timersMap.has(gapTimer!.id),
    false,
    "the old trailing timer is cleared by the immediate fire",
  );

  // Let the boundary read settle so the slot is free (the stale callback is
  // the overdue timer race, not a coalescing in-flight frame).
  loader.resolveNext({ n: 3 });
  await flush();
  await flush();

  // The captured overdue callback runs at t=751. The fixed callback routes
  // through invalidateEntry: the boundary fire stamped lastInvalidationAt =
  // T0+1750, so elapsed = 1 < 750 and it re-arms a fresh trailing timer
  // instead of issuing a duplicate read.
  clock.now = T0 + 1_751;
  staleGapCallback();
  assert.equal(loader.calls.length, 3, "the overdue stale callback produces zero duplicate reads");
  const rearmed = [...timersMap.values()].find((timer) => timer.at === T0 + 2_500);
  assert.ok(rearmed, "the re-routed callback re-arms a 749 ms trailing timer at t=2500");
  assert.equal(clock.pendingTimers, 2, "the 60 s poll plus the re-armed gap timer");

  release();
  store.dispose();
});

test("R3 R2-6: a loader throwing synchronously on call 1 clears the active slot, records the error and arms the retry poll; the next tick succeeds", async () => {
  const clock = new ManualClock();
  let calls = 0;
  const store = new ResourceStore<{ ok: number }, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    intervalMs: 1_000,
  });
  const load = (): Promise<{ ok: number }> => {
    calls += 1;
    if (calls === 1) throw new Error("r3-sync-throw-wedge");
    return Promise.resolve({ ok: 1 });
  };
  store.register<{ ok: number }>({
    key: "r3-sync-throw",
    load,
    intervalMs: 1_000,
  });
  const release = store.retain("r3-sync-throw");
  assert.equal(calls, 1, "the retain kick invokes the loader once");

  // The synchronous throw is captured by the read IIFE and folded as a
  // recorded error; drain the kick's rejection/finally chain.
  await flush();
  await flush();

  const entry = (
    store as unknown as {
      entries: Map<
        string,
        { activeRead: unknown; pollTimer: unknown; error: Error | null }
      >;
    }
  ).entries.get("r3-sync-throw");
  assert.ok(entry, "the entry exists");
  assert.equal(
    entry!.activeRead,
    null,
    "the synchronous-throw read must clear its active slot instead of wedging it",
  );
  assert.ok(
    entry!.error instanceof Error && entry!.error.message.includes("r3-sync-throw-wedge"),
    "the synchronous loader error is recorded on the entry",
  );
  assert.equal(clock.pendingTimers, 1, "the failed kick settlement arms the 1 s retry poll");

  // The retry tick fires the poll; call 2 succeeds and folds.
  clock.advance(1_000);
  await flush();
  await flush();
  assert.equal(calls, 2, "the retry poll invokes the loader again");
  const snap = store.getSnapshot<{ ok: number }>("r3-sync-throw");
  assert.equal(snap.status, "ready");
  assert.deepEqual(snap.data, { ok: 1 });
  assert.equal(entry!.activeRead, null, "the successful retry also clears its active slot");

  release();
  store.dispose();
});

test("R4 R3-2: a final release in the joined replacement-rejection gap makes commitMutation reject AbortError and keeps the overlay", async () => {
  // The commit's own quiet read (call 1) is superseded by an explicit fresh
  // replacement (call 2); the commit joins `entry.activeRead.promise` (the
  // replacement's outcome promise). Call 2 rejects with its RAW loader error
  // ("replacement failed"); a reaction attached to the raw loader promise
  // releases the last claim in the microtask gap AFTER the replacement IIFE
  // catch rejects the joined outcome promise but BEFORE the commit's join
  // continuation runs. Pre-R4 the unguarded `await active.promise` let the
  // raw error reject the commit; R4 routes it through the claim guard to
  // AbortError exactly like the first settlement catch.
  const clock = new ManualClock();
  const loader = gatedLoader<{ n: number }>();
  const store = new ResourceStore<unknown, string>({
    now: () => clock.now,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
  });
  const KEY = "r4-join-rejection-release";
  const handle = store.register<{ n: number }>({
    key: KEY,
    load: loader.load,
    intervalMs: 60_000,
  });
  const release = handle.retain();
  assert.equal(loader.calls.length, 1, "the retain kick starts the mount read");

  loader.resolve(0, { n: 1 });
  await flush();
  await flush();
  assert.deepEqual(store.getSnapshot<{ n: number }>(KEY).data, { n: 1 });

  const mutId = store.applyOptimistic(
    KEY,
    (data) => ({ n: data.n + 100 }),
    { id: "r4-r3-2" },
  );
  assert.deepEqual(
    store.getSnapshot<{ n: number }>(KEY).data,
    { n: 101 },
    "the optimistic overlay paints over the mount answer",
  );

  const commitP = store.commitMutation(mutId);
  assert.equal(loader.calls.length, 2, "the commit starts its quiet fresh read (call 1)");

  // Call 2: a deterministic superseding fresh replacement that the commit will
  // join once call 1 folds as superseded.
  const replacement = handle.refresh({ fresh: true });
  replacement.catch(() => undefined);
  assert.equal(loader.calls.length, 3, "the fresh replacement starts call 2");
  assert.equal(loader.calls[1].signal.aborted, true, "the commit read is aborted by the replacement");

  // Settle call 1 as a superseded read and let the commit advance to the join
  // await on call 2's active-read promise.
  loader.reject(1, abortError());
  await flush();
  await flush();

  // Reaction-order teeth: attached AFTER the store IIFE's await reaction on
  // the raw call-2 promise, so when call 2 rejects the IIFE catch runs first
  // (recording the raw error and rejecting the joined outcome promise), then
  // this reaction releases the final claim (refcount 0 + claimEpoch bump),
  // all before the commit's join-catch continuation.
  loader.calls[2].promise.catch(() => {
    release();
  });
  loader.reject(2, new Error("replacement failed"));

  await assert.rejects(commitP, isAbortErrorPred);
  await flush();
  await flush();

  const snap = store.getSnapshot<{ n: number }>(KEY);
  assert.equal(snap.optimistic, true, "the optimistic overlay record survives the terminal join rejection");
  assert.deepEqual(snap.data, { n: 101 }, "the snapshot stays the overlay composition {n:101}, never the raw failure");
  assert.equal(
    snap.error?.message,
    "replacement failed",
    "the replacement's own non-quiet failure is recorded on the entry, but the commit itself aborts as AbortError",
  );

  // The captured record is still indexed; a retry now hits the refcount gate
  // (the claim was released) and launches no read.
  await assert.rejects(() => store.commitMutation(mutId), isAbortErrorPred);
  assert.equal(loader.calls.length, 3, "the refcount-gated retry launches no additional read");

  store.dispose();
});
