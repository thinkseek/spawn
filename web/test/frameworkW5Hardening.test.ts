import assert from "node:assert/strict";
import { test } from "node:test";

import { ResourceStore } from "../src/framework/store.ts";
import type { FetchLike } from "../src/validated.ts";

// Regression suite for Wave 5 Track 5B / issue #472 item 3:
//  - a delayed (stale) abort rejection arriving AFTER a newer read settled
//    with HTTP 503 must not clobber the settled error/data/revision;
//  - a synchronous dispose() invoked from inside a snapshot listener must
//    not throw, resurrect timers, or break the in-flight notification to
//    sibling listeners;
//  - configureCadence re-arms the poll loop with the new delay.
//
// All timers are manual so the race orderings are deterministic; fetch
// deferreds are controlled independently of their AbortSignals (a fetch
// that ignores abort is simulated by settling the deferred manually).

const T0 = 1_700_000_000_000;

function flush(): Promise<void> {
  return new Promise((resolve) => setTimeout(resolve, 0));
}

class FakeHeaders {
  private readonly map: Map<string, string>;
  constructor(headers: Record<string, string>) {
    this.map = new Map();
    for (const [k, v] of Object.entries(headers)) this.map.set(k.toLowerCase(), v);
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

function abortError(): DOMException {
  return new DOMException("The operation was aborted.", "AbortError");
}

class ManualClock {
  now = T0;
  private readonly timers = new Map<number, { id: number; cb: () => void; at: number }>();
  private nextId = 0;

  readonly setTimer = (cb: () => void, delayMs: number): number => {
    const id = (this.nextId += 1);
    this.timers.set(id, { id, cb, at: this.now + delayMs });
    return id;
  };

  readonly clearTimer = (handle: unknown): void => {
    if (typeof handle === "number") this.timers.delete(handle);
  };

  get pendingTimers(): number {
    return this.timers.size;
  }

  /** Run every timer due by `ms` from the current clock, in scheduled order;
   * timers a callback arms at the firing time run too when due. */
  advance(ms: number): void {
    const target = this.now + ms;
    for (;;) {
      let due: { id: number; cb: () => void; at: number } | undefined;
      for (const timer of this.timers.values()) {
        if (timer.at <= target && (!due || timer.at < due.at || (timer.at === due.at && timer.id < due.id))) {
          due = timer;
        }
      }
      if (!due) break;
      this.timers.delete(due.id);
      this.now = due.at;
      due.cb();
    }
    this.now = target;
  }
}

interface Call {
  signal: AbortSignal;
  resolve(r: FakeResponse): void;
  reject(e: unknown): void;
}

class ControlledFetch {
  readonly calls: Call[] = [];
  readonly fetcher: FetchLike = async (url, init) => {
    const signal = (init?.signal as AbortSignal | undefined) ?? new AbortController().signal;
    let resolve!: (r: FakeResponse) => void;
    let reject!: (e: unknown) => void;
    const pending = new Promise<FakeResponse>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    this.calls.push({ signal, resolve: (r) => resolve(r), reject: (e) => reject(e) });
    return pending as unknown as Response;
  };
  resolve(i: number, r: FakeResponse): void {
    this.calls[i].resolve(r);
  }
  reject(i: number, e: unknown): void {
    this.calls[i].reject(e);
  }
}

function makeStore(cf: ControlledFetch, clock: ManualClock): ResourceStore {
  return new ResourceStore({
    fetch: cf.fetcher,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    now: () => clock.now,
  });
}

const norm = (raw: unknown): { n: number } => ({ n: (raw as { n: number }).n });

test("delayed stale AbortError after a newer SSE 503 settle keeps the 503 snapshot", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/a", normalize: norm, topics: ["work"] });
  const release = handle.retain();

  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  // An older routine poll is in flight (call 1).
  const poll = handle.refresh();
  assert.equal(cf.calls.length, 2);
  // An SSE topic invalidation starts a fresh read (call 2) and aborts call 1.
  store.invalidateTopics("work");
  assert.equal(cf.calls.length, 3);
  assert.equal(cf.calls[1].signal.aborted, true);

  // The newer read settles first with HTTP 503.
  cf.resolve(2, new FakeResponse(503, { error: "sse down" }));
  await flush();
  await flush();
  const settled = handle.snapshot();
  assert.equal(settled.error?.message, "HTTP 503: sse down");
  const settledRevision = settled.revision;

  // The superseded poll's cancellation rejection arrives late.
  cf.reject(1, abortError());
  await flush();
  await poll.catch(() => undefined);
  await flush();

  const after = handle.snapshot();
  assert.equal(after.error?.message, "HTTP 503: sse down", "delayed abort must not clobber settled 503");
  assert.deepEqual(after.data, { n: 1 });
  assert.equal(after.revision, settledRevision, "stale abort emits no snapshot bump");

  release();
  store.dispose();
});

test("dispose() synchronously inside an error listener preserves the error and clears timers", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/b", normalize: norm });
  const release = handle.retain();
  store.subscribe(() => {
    if (handle.snapshot().error) store.dispose();
  });

  cf.resolve(0, new FakeResponse(500, { error: "boom" }));
  await flush();
  await flush();

  assert.equal(handle.snapshot().error?.message, "HTTP 500: boom");
  assert.equal(clock.pendingTimers, 0, "dispose must clear the poll loop");
  // dispose is idempotent.
  assert.doesNotThrow(() => store.dispose());
  release();
});

test("dispose() inside a success listener leaves the settled data and no timers", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/c", normalize: norm });
  const release = handle.retain();
  store.subscribe(() => {
    if (handle.snapshot().status === "ready" && handle.snapshot().data?.n === 1) {
      store.dispose();
    }
  });

  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "e1" }));
  await flush();
  await flush();

  assert.equal(handle.snapshot().data?.n, 1);
  assert.equal(clock.pendingTimers, 0);
  release();
});

test("a delayed plain Error-shaped cancellation after 503 is also folded as stale", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/d", normalize: norm, topics: ["work"] });
  const release = handle.retain();

  cf.resolve(0, new FakeResponse(200, { n: 1 }));
  await flush();
  await flush();

  const poll = handle.refresh();
  store.invalidateTopics("work");
  cf.resolve(2, new FakeResponse(503, { error: "x" }));
  await flush();
  await flush();

  // A fetch layer that reports cancellation as a plain Error (no AbortError
  // name) on the superseded read.
  cf.reject(1, new Error("The operation was aborted"));
  await flush();
  await poll.catch(() => undefined);
  await flush();

  assert.equal(handle.snapshot().error?.message, "HTTP 503: x");
  release();
  store.dispose();
});

test("dispose in the first of two error listeners still notifies the sibling listener once", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/e", normalize: norm });
  const release = handle.retain();
  let secondCalls = 0;
  store.subscribe(() => {
    if (handle.snapshot().error) store.dispose();
  });
  const unsubscribeSecond = store.subscribe(() => {
    secondCalls += 1;
  });

  cf.resolve(0, new FakeResponse(502, { error: "bad gateway" }));
  await flush();
  await flush();

  assert.equal(handle.snapshot().error?.message, "HTTP 502: bad gateway");
  assert.equal(secondCalls, 1, "the in-flight notification copy still reaches sibling listeners");
  unsubscribeSecond();
  release();
});

test("configureCadence re-arms a pending poll with the new interval", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/cad", normalize: norm, intervalMs: 1000 });
  const release = handle.retain();

  cf.resolve(0, new FakeResponse(200, { n: 1 }));
  await flush();
  await flush();
  assert.equal(cf.calls.length, 1);
  assert.equal(clock.pendingTimers, 1, "routine poll armed at the 1000ms cadence");

  // Before the old interval elapses, switch to a 5000ms cadence.
  clock.advance(999);
  assert.equal(cf.calls.length, 1, "old cadence has not fired yet");
  store.configureCadence("/api/cad", { intervalMs: 5000 });
  assert.equal(clock.pendingTimers, 1, "the pending timer is replaced, not duplicated");

  clock.advance(1000); // total 1999ms: the old 1000ms deadline is past but the new one is not
  assert.equal(cf.calls.length, 1, "the replaced 1000ms timer must not fire");

  clock.advance(4000); // reaches the new 5000ms deadline measured from the re-arm
  assert.equal(cf.calls.length, 2, "poll fires at the new cadence");

  cf.resolve(1, new FakeResponse(200, { n: 2 }));
  await flush();
  await flush();
  release();
  store.dispose();
});

test("configureCadence switches the live cadence after SSE connects", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({
    url: "/api/live",
    normalize: norm,
    intervalMs: 1000,
    liveIntervalMs: 4000,
  });
  const release = handle.retain();

  cf.resolve(0, new FakeResponse(200, { n: 1 }));
  await flush();
  await flush();
  assert.equal(cf.calls.length, 1);

  store.setSseConnected(true);
  // The transition kicks an immediate fresh read (call 2) and clears the
  // disconnected-cadence timer until that read settles.
  assert.equal(cf.calls.length, 2);
  cf.resolve(1, new FakeResponse(200, { n: 2 }));
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 1, "live-cadence poll armed");

  clock.advance(1000);
  assert.equal(cf.calls.length, 2, "the old 1000ms disconnected interval no longer applies");
  clock.advance(3000); // 4000ms live interval
  assert.equal(cf.calls.length, 3, "poll fires on the live cadence");

  // Let that poll read settle so the loop re-arms its timer at the current
  // live interval, then shorten the live cadence: configureCadence must
  // replace the armed timer and the new delay governs the next fire.
  cf.resolve(2, new FakeResponse(200, { n: 3 }));
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 1);
  store.configureCadence("/api/live", { liveIntervalMs: 1500 });
  clock.advance(1499);
  assert.equal(cf.calls.length, 3);
  clock.advance(1);
  assert.equal(cf.calls.length, 4);

  cf.resolve(3, new FakeResponse(200, { n: 4 }));
  await flush();
  await flush();
  release();
  store.dispose();
});

test("configureCadence is a safe no-op for unknown URLs, unretained entries and disposed stores", () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  store.register<{ n: number }>({ url: "/api/idle", normalize: norm, intervalMs: 1000 });

  assert.doesNotThrow(() => store.configureCadence("/api/missing", { intervalMs: 1 }));
  assert.doesNotThrow(() => store.configureCadence("/api/idle", { intervalMs: 1 }));
  assert.equal(clock.pendingTimers, 0, "an unretained entry arms no timer");

  store.dispose();
  assert.doesNotThrow(() => store.configureCadence("/api/idle", { intervalMs: 1 }));
});
