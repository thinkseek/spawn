import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { existsSync, readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import {
  ResourceStore,
  type ResourceHandle,
  type ResourceReader,
} from "../src/framework/store.ts";
import { Validated, markFresh, type FetchLike } from "../src/validated.ts";
import { topicsOf, type LiveSignal } from "../src/stream.ts";
// Type-only here on purpose: the value import (and therefore React itself)
// is loaded dynamically inside the DOM-behavior tests below, AFTER the
// `process.env.NODE_ENV = "production"` assignment above — a static value
// import would evaluate react's CJS entry during module-linking, before the
// body sets NODE_ENV, and load the development build.
import type { KeyScrollAnchorApi } from "../src/framework/useKeyScrollAnchor.ts";
import { VirtualLayout } from "../src/framework/virtualList.ts";
import type { CausalChain as CausalChainModel } from "../src/causalTrace.ts";

// Production React build before any react import (the DOM-behavior tests at
// the end of this file mount real React 19 roots through the MiniDom harness).
process.env.NODE_ENV = "production";

const ts = (await import("typescript")).default;
const SRC = new URL("../src/", import.meta.url).href;

// Combined loader prelude:
//  - resolve: bundler-style extensionless relative imports under src
//    (homeApi.ts imports the extensionless "./api"; the .tsx graph of the
//    CausalChain DOM test imports "../ui");
//  - load: Node strips types but knows no JSX, so transpile src .tsx with
//    the same TypeScript settings as webRenderSmoke/agentsConsoleRendered.
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (
      specifier.startsWith(".") &&
      context.parentURL?.startsWith(SRC) &&
      !/\.[cm]?[jt]sx?$/.test(specifier)
    ) {
      for (const suffix of [".ts", ".tsx"]) {
        const url = new URL(specifier + suffix, context.parentURL);
        if (existsSync(url)) return { url: url.href, shortCircuit: true };
      }
    }
    return nextResolve(specifier, context);
  },
  load(url, context, nextLoad) {
    if (!url.startsWith(SRC) || !url.split("?")[0].endsWith(".tsx")) {
      return nextLoad(url, context);
    }
    const { outputText } = ts.transpileModule(readFileSync(new URL(url.split("?")[0]), "utf8"), {
      fileName: fileURLToPath(url),
      compilerOptions: {
        jsx: ts.JsxEmit.ReactJSX,
        module: ts.ModuleKind.ESNext,
        target: ts.ScriptTarget.ES2022,
      },
    });
    return { format: "module", source: outputText, shortCircuit: true };
  },
});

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
  async text(): Promise<string> {
    return JSON.stringify(this.body);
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
  /** Request headers with lower-cased keys (the reader builds a plain record). */
  headers: Record<string, string>;
  resolve(r: FakeResponse): void;
  reject(e: unknown): void;
}

function headersToRecord(headers: RequestInit["headers"]): Record<string, string> {
  const out: Record<string, string> = {};
  if (!headers) return out;
  if (typeof Headers !== "undefined" && headers instanceof Headers) {
    headers.forEach((value, key) => {
      out[key.toLowerCase()] = value;
    });
  } else if (Array.isArray(headers)) {
    for (const [key, value] of headers) out[String(key).toLowerCase()] = String(value);
  } else {
    for (const [key, value] of Object.entries(headers as Record<string, unknown>)) {
      out[key.toLowerCase()] = String(value);
    }
  }
  return out;
}

class ControlledFetch {
  readonly calls: Call[] = [];
  readonly fetcher: FetchLike = async (url, init) => {
    const signal = (init?.signal as AbortSignal | undefined) ?? new AbortController().signal;
    const headers = headersToRecord(init?.headers);
    let resolve!: (r: FakeResponse) => void;
    let reject!: (e: unknown) => void;
    const pending = new Promise<FakeResponse>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    this.calls.push({ signal, headers, resolve: (r) => resolve(r), reject: (e) => reject(e) });
    return pending as unknown as Response;
  };
  resolve(i: number, r: FakeResponse): void {
    this.calls[i].resolve(r);
  }
  reject(i: number, e: unknown): void {
    this.calls[i].reject(e);
  }
}

function makeStore(cf: ControlledFetch, clock: ManualClock): ResourceStore<LiveSignal, string> {
  // Wave 6 decoupling: the kernel receives the ETag/304 reader, the real
  // fresh-signal marker and the SSE topic resolver as injections, matching
  // web/src/appStore.ts production wiring. Without markFresh the fresh
  // reset/reconcile reads below would send max-age=1 instead of no-cache.
  return new ResourceStore<LiveSignal, string>({
    reader: new Validated(cf.fetcher),
    markFresh,
    resolveTopics: topicsOf,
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

// ---- R2 P1-1: sign-out / auth-epoch resetData() ---------------------------

test("P1-1a resetData clears cached Home and a released task-gate's data and overlays immediately", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);

  const home = store.register<{ n: number }>({ url: "/api/home", normalize: norm, topics: ["fleet"] });
  const releaseHome = home.retain();
  cf.resolve(0, new FakeResponse(200, { n: 11 }, { ETag: "etag-home" }));
  await flush();
  await flush();
  assert.deepEqual(home.snapshot().data, { n: 11 });
  assert.equal(home.snapshot().etag, "etag-home");

  // A task-gate resource that was claimed, loaded, optimistically overlaid
  // and then released (refcount 0): reset must still wipe its cache and the
  // mutation index (the sign-out leak crossed the refcount boundary).
  const gate = store.register<{ n: number }>({ url: "/api/tasks/42/gate", normalize: norm });
  const releaseGate = gate.retain();
  cf.resolve(1, new FakeResponse(200, { n: 5 }, { ETag: "etag-gate" }));
  await flush();
  await flush();
  const mutId = store.applyOptimistic(
    "/api/tasks/42/gate",
    (data) => ({ n: data.n + 100 }),
    { id: "gate-opt-reset" },
  );
  assert.equal(gate.snapshot().optimistic, true);
  assert.deepEqual(gate.snapshot().data, { n: 105 });
  releaseGate();

  store.resetData();

  const homeSnap = home.snapshot();
  assert.equal(homeSnap.data, null);
  assert.equal(homeSnap.serverData, null);
  assert.equal(homeSnap.status, "idle");
  assert.equal(homeSnap.error, null);
  assert.equal(homeSnap.etag, null);
  assert.equal(homeSnap.updatedAt, null);
  assert.equal(homeSnap.optimistic, false);

  const gateSnap = gate.snapshot();
  assert.equal(gateSnap.data, null);
  assert.equal(gateSnap.serverData, null);
  assert.equal(gateSnap.status, "idle");
  assert.equal(gateSnap.error, null);
  assert.equal(gateSnap.etag, null);
  assert.equal(gateSnap.updatedAt, null);
  assert.equal(gateSnap.optimistic, false);

  // The overlay record and its id index are gone: the old id is unknown.
  await assert.rejects(store.commitMutation(mutId), /unknown optimistic mutation/);
  assert.doesNotThrow(() => store.rollbackMutation(mutId));

  // Home is still retained, so reset armed exactly one 0ms trailing tick.
  assert.equal(clock.pendingTimers, 1);
  releaseHome();
  store.dispose();
});

test("P1-1b the reset trailing tick's 503 leaves data null and records the HTTP error", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const home = store.register<{ n: number }>({ url: "/api/home-reset-503", normalize: norm });
  const release = home.retain();

  cf.resolve(0, new FakeResponse(200, { n: 1 }));
  await flush();
  await flush();
  assert.deepEqual(home.snapshot().data, { n: 1 });

  store.resetData();
  assert.equal(home.snapshot().data, null);
  assert.equal(cf.calls.length, 1, "reset itself starts no fetch; the 0ms tick does");

  clock.advance(0);
  assert.equal(cf.calls.length, 2, "the reset 0ms timer fires one trailing fresh read");
  assert.equal(cf.calls[1].headers["cache-control"], "no-cache");

  cf.resolve(1, new FakeResponse(503, { error: "reset downstream" }));
  await flush();
  await flush();

  const snap = home.snapshot();
  assert.equal(snap.data, null, "a failed reset reload must not resurrect cached data");
  assert.equal(snap.status, "error");
  assert.equal(snap.error?.message, "HTTP 503: reset downstream");

  release();
  store.dispose();
});

test("P1-1c releasing after reset cancels the 0ms trailing tick and starts no fetch", () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/home-reset-release", normalize: norm });
  const release = handle.retain();

  // Call 0 is still in flight when reset runs; reset aborts it and arms the
  // retained-entry trailing tick.
  store.resetData();
  assert.equal(clock.pendingTimers, 1);

  release();
  assert.equal(clock.pendingTimers, 0, "release clears the reset trailing timer");

  clock.advance(0);
  assert.equal(cf.calls.length, 1, "the cancelled tick must not start a fetch");

  store.dispose();
});

test("P1-1d the reset trailing read is fresh no-cache while the initial retain read was max-age=1", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/home-reset-fresh", normalize: norm });
  const release = handle.retain();

  assert.equal(cf.calls[0].headers["cache-control"], "max-age=1", "the retain read is routine");
  cf.resolve(0, new FakeResponse(200, { n: 1 }));
  await flush();
  await flush();

  store.resetData();
  clock.advance(0);
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].headers["cache-control"], "no-cache", "the reset re-kick is fresh");
  assert.equal(cf.calls[1].headers["if-none-match"], undefined, "reset dropped the entry ETag");

  cf.resolve(1, new FakeResponse(200, { n: 2 }, { ETag: "e2" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 2 });
  assert.equal(handle.snapshot().etag, "e2");

  release();
  store.dispose();
});

test("P1-1e a reader invoking fail after reset gets AbortError and the injected fail builder is never called", () => {
  const clock = new ManualClock();
  let capturedFail: ((status: number, detail: string) => Error) | null = null;
  let injectedFailCalls = 0;
  const fakeReader = {
    async read(
      _url: string,
      _normalize: unknown,
      opts: { fail: (status: number, detail: string) => Error; isCurrent: () => boolean },
    ): Promise<unknown> {
      capturedFail = opts.fail;
      // The test drives the captured fail directly; the read itself stays pending.
      await new Promise<void>(() => undefined);
      return null;
    },
    etagOf(): string | null {
      return null;
    },
  } as unknown as ResourceReader;

  const store = new ResourceStore({
    reader: fakeReader,
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    now: () => clock.now,
    fail: () => {
      injectedFailCalls += 1;
      return new Error("injected app fail");
    },
  });
  const handle = store.register<{ n: number }>({ url: "/api/home-reset-fail", normalize: norm });
  const release = handle.retain();

  assert.ok(capturedFail, "the injected reader received the wrapped fail callback");
  store.resetData();

  assert.throws(
    () => capturedFail?.(401, "unauthorized"),
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );
  assert.equal(injectedFailCalls, 0, "the epoch guard blocks the app fail/401 side effects");

  release();
  store.dispose();
});

// ---- R3 P1-1/P1-2/P1-3: Round 3 surgical author fixes -------------------

test("R3 P1-1 setSseConnected(false, { kick: false }) preserves the reset timer while the default still kicks", async () => {
  // Phase A: the sign-out bridge's stop-like mapping must be a no-kick
  // transition: it must neither clear resetData()'s armed 0ms trailing timer
  // nor start a read of its own.
  {
    const clock = new ManualClock();
    const cf = new ControlledFetch();
    const store = makeStore(cf, clock);
    const handle = store.register<{ n: number }>({
      url: "/api/r3-kick-option",
      normalize: norm,
      topics: ["work"],
    });
    const release = handle.retain();

    assert.equal(cf.calls.length, 1);
    cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "e1" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 1 });

    store.setSseConnected(true);
    assert.equal(cf.calls.length, 2);
    assert.equal(cf.calls[1].headers["cache-control"], "no-cache");
    cf.resolve(1, new FakeResponse(200, { n: 2 }, { ETag: "e2" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 2 });

    store.resetData();
    assert.equal(handle.snapshot().data, null);
    assert.equal(clock.pendingTimers, 1, "reset arms one 0ms trailing timer");

    store.setSseConnected(false, { kick: false });
    assert.equal(store.isSseConnected, false);
    assert.equal(clock.pendingTimers, 1, "kick:false must not clear the reset timer");
    assert.equal(cf.calls.length, 2, "kick:false must not start a read");

    clock.advance(0);
    assert.equal(cf.calls.length, 3, "the preserved reset tick still starts the trailing read");
    assert.equal(cf.calls[2].headers["cache-control"], "no-cache");
    cf.resolve(2, new FakeResponse(200, { n: 3 }, { ETag: "e3" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 3 });

    release();
    store.dispose();
  }

  // Phase B: the backward-compatible default (no options) keeps the old
  // behavior — a disconnect clears the pending reset timer and kicks now.
  {
    const clock = new ManualClock();
    const cf = new ControlledFetch();
    const store = makeStore(cf, clock);
    const handle = store.register<{ n: number }>({ url: "/api/r3-kick-default", normalize: norm });
    const release = handle.retain();

    cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "e1" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 1 });

    store.setSseConnected(true);
    assert.equal(cf.calls.length, 2);
    cf.resolve(1, new FakeResponse(200, { n: 2 }, { ETag: "e2" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 2 });

    store.resetData();
    assert.equal(clock.pendingTimers, 1);

    store.setSseConnected(false);
    assert.equal(store.isSseConnected, false);
    assert.equal(clock.pendingTimers, 0, "the default disconnect clears the reset timer");
    assert.equal(cf.calls.length, 3, "the default disconnect kicks an immediate fresh read");
    assert.equal(cf.calls[2].headers["cache-control"], "no-cache");

    cf.resolve(2, new FakeResponse(200, { n: 9 }, { ETag: "e9" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 9 });

    release();
    store.dispose();
  }
});

test("R3 P1-2 an aborted superseded routine poll must not clear a coalesced SSE burst flag", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({
    url: "/api/r3-burst",
    normalize: norm,
    topics: ["work"],
  });
  const release = handle.retain();

  // Call 0: the initial retain read, settled before the burst scenario.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });

  // Call 1: a routine (non-fresh) poll started by the view poll loop.
  const routinePoll = handle.refresh();
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].headers["cache-control"], "max-age=1");

  // Seven SSE invalidation frames in one burst. Frame 1 supersedes the
  // routine poll with a fresh read (call 2); frames 2..7 coalesce onto the
  // pendingInvalidation flag and must not start more reads.
  for (let i = 0; i < 7; i += 1) store.invalidateTopics("work");
  assert.equal(cf.calls.length, 3);
  assert.equal(cf.calls[1].signal.aborted, true, "frame 1 aborts the routine poll");
  assert.equal(cf.calls[2].signal.aborted, false);
  assert.equal(cf.calls[2].headers["cache-control"], "no-cache");

  // The superseded routine poll settles with AbortError; its finally and
  // queued microtasks drain BEFORE the fresh replacement resolves.
  cf.reject(1, abortError());
  await flush();
  await flush();
  await routinePoll.catch(() => undefined);
  await flush();

  // With the ownership guard, the stale poll's finally must not touch the
  // burst flag while the fresh replacement still owns the active slot.
  assert.equal(cf.calls.length, 3, "the aborted poll's finally must not swallow the burst");

  // Resolve the fresh burst read (call 2): its own finally sees the flag and
  // arms the single coalesced trailing fresh read (call 3).
  cf.resolve(2, new FakeResponse(200, { n: 200 }, { ETag: "e2" }));
  await flush();
  await flush();
  await flush();
  assert.equal(cf.calls.length, 4, "the burst converges to exactly one trailing fresh read");
  assert.equal(cf.calls[3].headers["cache-control"], "no-cache");

  cf.resolve(3, new FakeResponse(200, { n: 300 }, { ETag: "e3" }));
  await flush();
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 300 }, "the trailing read converges to the post-burst state");

  release();
  store.dispose();
});

// ---- R3 P1-1 end-to-end wiring through the real api/appStore singletons --

class R3MemoryStorage {
  private readonly map = new Map<string, string>();
  get length(): number {
    return this.map.size;
  }
  key(index: number): string | null {
    return [...this.map.keys()][index] ?? null;
  }
  getItem(key: string): string | null {
    return this.map.has(key) ? (this.map.get(key) as string) : null;
  }
  setItem(key: string, value: string): void {
    this.map.set(key, String(value));
  }
  removeItem(key: string): void {
    this.map.delete(key);
  }
  clear(): void {
    this.map.clear();
  }
}

interface R3HomeCall {
  url: string;
  auth: string | null;
  cacheControl: string | null;
}

interface R3AuthCall {
  url: string;
  auth: string | null;
}

interface R3IntegrationEnv {
  win: EventTarget;
  api: typeof import("../src/api.ts");
  appStore: ResourceStore;
  HOME_URL: string;
  homeCalls: R3HomeCall[];
  logoutCalls: R3AuthCall[];
  resetHomeCalls: () => void;
  realWait: (ms: number) => Promise<void>;
  waitForLive: () => Promise<void>;
  waitForHomeData: () => Promise<void>;
}

let r3EnvPromise: Promise<R3IntegrationEnv> | null = null;

async function getR3IntegrationEnv(): Promise<R3IntegrationEnv> {
  if (r3EnvPromise) return r3EnvPromise;
  r3EnvPromise = (async (): Promise<R3IntegrationEnv> => {
    // Install the minimal browser globals api.ts / LiveStream touch at module
    // scope and at event time. The window EventTarget is the SAME instance for
    // both integration tests because api.ts registers its storage listener on
    // the window object captured at import.
    const localStorage = new R3MemoryStorage();
    const sessionStorage = new R3MemoryStorage();
    const win = new EventTarget();
    (win as unknown as { location: { href: string } }).location = {
      href: "http://127.0.0.1:8787/",
    };
    (win as unknown as { history: { replaceState: () => void } }).history = {
      replaceState() {},
    };
    (win as unknown as { localStorage: R3MemoryStorage }).localStorage = localStorage;
    (win as unknown as { sessionStorage: R3MemoryStorage }).sessionStorage = sessionStorage;
    (globalThis as Record<string, unknown>).window = win;
    (globalThis as Record<string, unknown>).localStorage = localStorage;
    (globalThis as Record<string, unknown>).sessionStorage = sessionStorage;
    // No BroadcastChannel/locks: LiveStream takes the solo-leader path and
    // connects directly to the fetch router below.
    (globalThis as Record<string, unknown>).BroadcastChannel = undefined;

    const homeFixture = JSON.parse(
      readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"),
    ) as unknown;

    const homeCalls: R3HomeCall[] = [];
    const logoutCalls: R3AuthCall[] = [];
    const encoder = new TextEncoder();
    const readyFrame =
      'event: ready\ndata: {"latest_event_id": 101, "replayed": 0}\n\n';

    globalThis.fetch = (async (url: unknown, init?: RequestInit) => {
      const u = String(url);
      const headers = headersToRecord(init?.headers);
      if (u.startsWith("/api/stream")) {
        const stream = new ReadableStream({
          start(controller) {
            controller.enqueue(encoder.encode(readyFrame));
          },
        });
        return {
          status: 200,
          ok: true,
          body: stream,
          headers: { get: () => null },
          async json() {
            return null;
          },
          async arrayBuffer() {
            return new ArrayBuffer(0);
          },
        } as unknown as Response;
      }
      if (u.startsWith("/api/auth/logout")) {
        // R4 late-cleanup logout path: a successful device logout is a real
        // sign-out epoch ("signed_out"). The body matches logoutDeviceWithFetch's
        // strict normalizer ({signed_out, revoked} booleans).
        logoutCalls.push({ url: u, auth: headers.authorization ?? null });
        return new FakeResponse(200, { signed_out: true, revoked: true }) as unknown as Response;
      }
      if (u.startsWith("/api/home")) {
        homeCalls.push({
          url: u,
          auth: headers.authorization ?? null,
          cacheControl: headers["cache-control"] ?? null,
        });
        return new FakeResponse(200, homeFixture, { ETag: "r3-home-etag" }) as unknown as Response;
      }
      return new FakeResponse(404, { error: `R3 harness unexpected URL ${u}` }) as unknown as Response;
    }) as typeof fetch;

    // The resolve hook registered at module top makes the extensionless
    // "./api" import inside homeApi.ts resolve to ./api.ts.
    const api = await import("../src/api.ts");
    const { appStore } = await import("../src/appStore.ts");
    const { HOME_URL } = await import("../src/homeApi.ts");

    const realWait = (ms: number): Promise<void> =>
      new Promise((resolve) => setTimeout(resolve, ms));

    const waitFor = async (predicate: () => boolean, label: string, timeoutMs = 3000): Promise<void> => {
      const deadline = Date.now() + timeoutMs;
      while (!predicate()) {
        if (Date.now() > deadline) throw new Error(`R3 integration harness timed out waiting for ${label}`);
        await realWait(10);
      }
    };

    return {
      win,
      api,
      appStore,
      HOME_URL,
      homeCalls,
      logoutCalls,
      resetHomeCalls: () => {
        homeCalls.length = 0;
      },
      realWait,
      waitForLive: () => waitFor(() => api.live.status.state === "live", "live status live"),
      waitForHomeData: () =>
        waitFor(() => appStore.getSnapshot(HOME_URL).data !== null, "Home fixture folded"),
    };
  })();
  return r3EnvPromise;
}

test("R3 P1-1 cross-tab signed_out storage event starts no Home read before the consumer releases", async () => {
  const env = await getR3IntegrationEnv();
  const { api, appStore, HOME_URL, realWait } = env;
  env.resetHomeCalls();

  // A cookie/header-authenticated session with a fully valid Home answer.
  api.setServeToken("r3-cross-tab-token");
  const releaseHome = appStore.retain(HOME_URL);
  try {
    await env.waitForHomeData();
    assert.ok(appStore.getSnapshot(HOME_URL).data, "pre-signout Home must load the fixture");
    await realWait(30); // settle the initial read's poll re-arm

    api.live.start();
    await env.waitForLive();
    await realWait(60); // let the live-status kick and the ready-frame burst settle

    const homeBefore = env.homeCalls.length;
    assert.ok(homeBefore >= 1, "the retained Home must have fetched at least once");
    assert.equal(appStore.isSseConnected, true);
    assert.ok(appStore.getSnapshot(HOME_URL).data !== null);

    // Exact cross-tab sign-out event the browser delivers to this tab.
    const event = new Event("storage");
    Object.defineProperty(event, "key", { value: "spawn.serve.token" });
    Object.defineProperty(event, "newValue", { value: null });
    Object.defineProperty(event, "oldValue", { value: "r3-cross-tab-token" });
    env.win.dispatchEvent(event);

    assert.equal(api.live.status.state, "idle", "live.stop() emits the terminal idle status");
    assert.equal(appStore.isSseConnected, false);
    // The fixed ordering + kick:false mapping must not start a Home read
    // synchronously inside the storage handler.
    assert.equal(env.homeCalls.length, homeBefore, "sign-out dispatch must not kick a Home read");

    // React releases the Home consumer before resetData()'s 0ms tick fires;
    // release() cancels that trailing timer.
    releaseHome();
    await flush();
    await realWait(60);

    assert.equal(env.homeCalls.length, homeBefore, "no post-sign-out Home fetch may occur");
    assert.equal(
      appStore.getSnapshot(HOME_URL).data,
      null,
      "the auth-epoch wipe must stay null (no cookie-200 repopulation)",
    );
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R3 P1-1 same-tab setServeToken(null) while live is live starts no Home read before release", async () => {
  const env = await getR3IntegrationEnv();
  const { api, appStore, HOME_URL, realWait } = env;
  env.resetHomeCalls();

  api.setServeToken("r3-same-tab-token");
  const releaseHome = appStore.retain(HOME_URL);
  try {
    await env.waitForHomeData();
    assert.ok(appStore.getSnapshot(HOME_URL).data, "pre-signout Home must load the fixture");
    await realWait(30);

    // The previous test's cleanup stopped the singleton; restart it and wait
    // for the ready frame again.
    api.live.start();
    await env.waitForLive();
    await realWait(60);

    const homeBefore = env.homeCalls.length;
    assert.ok(homeBefore >= 1);
    assert.equal(appStore.isSseConnected, true);
    assert.ok(appStore.getSnapshot(HOME_URL).data !== null);

    // The exact same-tab sign-out path (sign-out button -> setServeToken).
    api.setServeToken(null);

    assert.equal(api.live.status.state, "idle");
    assert.equal(appStore.isSseConnected, false);
    assert.equal(env.homeCalls.length, homeBefore, "setServeToken(null) must not kick a Home read");

    releaseHome();
    await flush();
    await realWait(60);

    assert.equal(env.homeCalls.length, homeBefore, "no post-sign-out Home fetch may occur");
    assert.equal(appStore.getSnapshot(HOME_URL).data, null);
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

// ---- R4 Round-4 ultra-surgical fix: signed-out epochs must never arm the
//      0ms revalidation timer while React cleanup is still delayed ---------
//
// Codex Mac24 High R3's sole blocking P1: the R3 double-lock stopped SSE
// first and mapped the terminal status to kick:false, but resetData() still
// armed an unconditional 0ms trailing revalidation for every retained entry.
// In the late-cleanup ordering the 0ms timer fires BEFORE React releases the
// Home consumer; the mock (and in production the still-valid device cookie)
// answers GET /api/home with 200 and repopulates the wiped snapshot. The R4
// fix carries an AuthEpochReason ("signed_out" vs "updated") all the way to
// resetData({ revalidate }), so sign-out wipes arm no timer; token swaps and
// cookie binds keep the deferred refresh.

/** Bring the real singleton appStore Home to a loaded, live-SSE, settled
 *  state with one retained claim, and return the Home call count just before
 *  the R4 trigger. The caller owns the returned release closure. */
async function setupR4RetainedLiveHome(
  env: R3IntegrationEnv,
  token: string,
): Promise<{ releaseHome: () => void; homeBefore: number }> {
  const { api, appStore, HOME_URL, realWait } = env;
  env.resetHomeCalls();
  api.setServeToken(token);
  const releaseHome = appStore.retain(HOME_URL);
  await env.waitForHomeData();
  assert.ok(appStore.getSnapshot(HOME_URL).data, "pre-signout Home must load the fixture");
  await realWait(30); // settle the initial read's poll re-arm
  api.live.start();
  await env.waitForLive();
  await realWait(60); // let the live-status kick and the ready-frame burst settle
  await realWait(20); // drain any trailing microtask/poll re-arm
  assert.equal(appStore.isSseConnected, true, "setup reaches the live SSE bridge state");
  assert.ok(appStore.getSnapshot(HOME_URL).data !== null, "Home stays populated before the trigger");
  const homeBefore = env.homeCalls.length;
  assert.ok(homeBefore >= 1, "the retained Home must have fetched at least once");
  return { releaseHome, homeBefore };
}

/** Reproduce Codex's exact late-cleanup ordering: keep Home retained (the
 *  release closure is NOT invoked), drain REAL timers for well over the old
 *  0ms reset tick with the cookie-200 Home responder wired, assert zero new
 *  Home fetches and a null snapshot BEFORE release; then perform the late
 *  React cleanup release and assert the same AFTER release. */
async function assertR4LateCleanupNoRepopulation(
  env: R3IntegrationEnv,
  releaseHome: () => void,
  homeBefore: number,
  scenario: string,
): Promise<void> {
  const { appStore, HOME_URL, realWait } = env;

  // React's effect cleanup is delayed: Home is still retained here. A 100ms
  // real-timer drain is far longer than the old resetData() 0ms tick.
  await realWait(100);
  assert.equal(
    env.homeCalls.length,
    homeBefore,
    `${scenario}: zero post-wipe Home fetches while Home is still retained`,
  );
  assert.equal(
    appStore.getSnapshot(HOME_URL).data,
    null,
    `${scenario}: snapshot.data must stay null before the late release`,
  );

  // Only now does React unmount and release the Home consumer.
  releaseHome();
  await flush();
  await realWait(60);
  assert.equal(
    env.homeCalls.length,
    homeBefore,
    `${scenario}: zero Home fetches after the late release`,
  );
  assert.equal(
    appStore.getSnapshot(HOME_URL).data,
    null,
    `${scenario}: snapshot.data must stay null after the late release`,
  );
}

test("R4 P1 late-cleanup cross-tab signed_out: retained Home drains real timers with zero post-wipe fetches", async () => {
  const env = await getR3IntegrationEnv();
  const { api, win, realWait } = env;
  const { releaseHome, homeBefore } = await setupR4RetainedLiveHome(env, "r4-cross-tab-token");
  try {
    // Exact cross-tab sign-out event the browser delivers to this tab.
    const event = new Event("storage");
    Object.defineProperty(event, "key", { value: "spawn.serve.token" });
    Object.defineProperty(event, "newValue", { value: null });
    Object.defineProperty(event, "oldValue", { value: "r4-cross-tab-token" });
    win.dispatchEvent(event);

    assert.equal(api.live.status.state, "idle", "the storage handler stops SSE first");
    assert.equal(env.appStore.isSseConnected, false);
    assert.equal(env.homeCalls.length, homeBefore, "the dispatch itself starts no Home read");
    assert.equal(env.appStore.getSnapshot(env.HOME_URL).data, null, "the signed-out wipe is synchronous");

    await assertR4LateCleanupNoRepopulation(env, releaseHome, homeBefore, "cross-tab signed_out");
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R4 P1 late-cleanup same-tab setServeToken(null): retained Home drains real timers with zero post-wipe fetches", async () => {
  const env = await getR3IntegrationEnv();
  const { api, realWait } = env;
  const { releaseHome, homeBefore } = await setupR4RetainedLiveHome(env, "r4-same-tab-token");
  try {
    // The exact same-tab sign-out path (sign-out button -> setServeToken).
    api.setServeToken(null);

    assert.equal(api.live.status.state, "idle", "setServeToken(null) stops SSE before the epoch");
    assert.equal(env.appStore.isSseConnected, false);
    assert.equal(env.homeCalls.length, homeBefore, "setServeToken(null) itself starts no Home read");
    assert.equal(env.appStore.getSnapshot(env.HOME_URL).data, null, "the signed-out wipe is synchronous");

    await assertR4LateCleanupNoRepopulation(env, releaseHome, homeBefore, "same-tab setServeToken(null)");
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R4 P1 late-cleanup logoutCurrentDevice() 200: retained Home drains real timers with zero post-wipe fetches", async () => {
  const env = await getR3IntegrationEnv();
  const { api, realWait } = env;
  const { releaseHome, homeBefore } = await setupR4RetainedLiveHome(env, "r4-logout-token");
  try {
    const logoutBefore = env.logoutCalls.length;
    const result = await api.logoutCurrentDevice();
    assert.equal(result.ok, true, "the mock /api/auth/logout answers signed_out+revoked 200");
    assert.equal(env.logoutCalls.length, logoutBefore + 1, "logoutCurrentDevice issued exactly one POST");
    assert.equal(api.live.status.state, "idle", "a successful logout stops SSE before the epoch");
    assert.equal(env.appStore.isSseConnected, false);
    assert.equal(env.homeCalls.length, homeBefore, "the logout epoch starts no Home read synchronously");
    assert.equal(env.appStore.getSnapshot(env.HOME_URL).data, null, "the signed-out wipe is synchronous");

    await assertR4LateCleanupNoRepopulation(env, releaseHome, homeBefore, "logoutCurrentDevice");
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R4 positive control setServeToken(null, { keepLive: true }) still revalidates and refreshes retained Home", async () => {
  const env = await getR3IntegrationEnv();
  const { api, appStore, HOME_URL, realWait } = env;
  const { releaseHome, homeBefore } = await setupR4RetainedLiveHome(env, "r4-keeplive-token");
  try {
    // Cookie-bind completion (App session bootstrap / DeviceAuthModal): the
    // bearer is cleared because the device cookie now authenticates, but the
    // epoch reason stays "updated" and the live stream is kept.
    api.setServeToken(null, { keepLive: true });

    assert.equal(appStore.getSnapshot(HOME_URL).data, null, "the updated epoch still wipes first");
    assert.equal(env.homeCalls.length, homeBefore, "the trigger itself starts no synchronous read");

    // The default revalidate:true path arms the 0ms trailing fresh read,
    // which must execute and fold the cookie-200 Home fixture back in.
    await env.waitForHomeData();
    await realWait(30);
    assert.ok(appStore.getSnapshot(HOME_URL).data !== null, "retained Home refreshes after the keepLive epoch");
    assert.equal(env.homeCalls.length, homeBefore + 1, "exactly one trailing revalidation fetch runs");
    const trailing = env.homeCalls[env.homeCalls.length - 1];
    assert.equal(trailing.cacheControl, "no-cache", "the reset trailing read is fresh no-cache");
    assert.equal(trailing.auth, null, "the cleared bearer is absent; the mock 200 stands in for the device cookie");
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R4 positive control cross-tab token_updated still revalidates retained Home with the new credential", async () => {
  const env = await getR3IntegrationEnv();
  const { api, win, appStore, HOME_URL, realWait } = env;
  const oldToken = "r4-token-before-update";
  const newToken = "r4-token-after-update";
  const { releaseHome, homeBefore } = await setupR4RetainedLiveHome(env, oldToken);
  try {
    const event = new Event("storage");
    Object.defineProperty(event, "key", { value: "spawn.serve.token" });
    Object.defineProperty(event, "newValue", { value: newToken });
    Object.defineProperty(event, "oldValue", { value: oldToken });
    win.dispatchEvent(event);

    assert.equal(appStore.getSnapshot(HOME_URL).data, null, "the token_updated epoch wipes first");
    assert.equal(env.homeCalls.length, homeBefore, "the storage dispatch starts no synchronous read");

    await env.waitForHomeData();
    await realWait(30);
    assert.ok(appStore.getSnapshot(HOME_URL).data !== null, "retained Home refreshes after token_updated");
    assert.equal(env.homeCalls.length, homeBefore + 1, "exactly one trailing revalidation fetch runs");
    const trailing = env.homeCalls[env.homeCalls.length - 1];
    assert.equal(trailing.cacheControl, "no-cache", "the reset trailing read is fresh no-cache");
    assert.equal(trailing.auth, `Bearer ${newToken}`, "the revalidation carries the NEW token");
  } finally {
    releaseHome();
    api.live.stop();
    await realWait(40);
  }
});

test("R4 ResourceStore.resetData({ revalidate: false }) arms no timer and starts no fetch while refcount > 0", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({ url: "/api/r4-no-revalidate", normalize: norm });
  const release = handle.retain();

  // The initial retained load settles and re-arms the routine poll timer.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r4-unit-etag" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(clock.pendingTimers, 1, "the settled retain read armed the routine poll");

  // Sign-out wipe with revalidate:false while the consumer is STILL retained
  // (refcount > 0): the routine timer is cleared and no 0ms tick is armed.
  store.resetData({ revalidate: false });
  assert.equal(handle.snapshot().data, null);
  assert.equal(handle.snapshot().serverData, null);
  assert.equal(handle.snapshot().status, "idle");
  assert.equal(handle.snapshot().etag, null);
  assert.equal(clock.pendingTimers, 0, "revalidate:false arms zero timers even with refcount > 0");

  // Advancing the manual clock far past every cadence triggers no read.
  clock.advance(100_000);
  assert.equal(cf.calls.length, 1, "the signed-out retained entry starts no revalidation fetch");
  assert.equal(handle.snapshot().data, null);

  // A late release likewise arms nothing.
  release();
  clock.advance(100_000);
  assert.equal(cf.calls.length, 1);
  assert.equal(clock.pendingTimers, 0);
  store.dispose();
});

// ---- R5 Round-5 ADT closure: explicit `suspended` lifecycle --------------
//
// Codex R4's sole remaining P1 after the R4 `revalidate` flag: the sign-out
// wipe armed no 0ms timer, but the store had no explicit suspended state, so
// two settlement/visibility paths could still repopulate the wiped Home while
// React's sign-out cleanup was delayed:
//   1. an in-flight kick()/pollTick() aborted by the wipe settles and its
//      `.finally` / post-await re-arm schedules the poll loop again (the
//      retained Home then fetches on the 5s fast cadence);
//   2. a hidden tab receives the cross-tab `storage signed_out` event and
//      then fires `visibilitychange` back to "visible" BEFORE release, and
//      setVisibility immediately kicks a fresh cookie-200 Home read.
// R5 adds the `suspended` ADT state that gates every scheduling/fetch entry
// point and exits only on a fresh-session retain (registry total refcount 0),
// `resume()`, or a revalidating `resetData({ revalidate: true })`.

test("R5 ADT: an in-flight kick() cancelled by sign-out settles without re-arming the poll loop", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({
    url: "/api/r5-kick-cancel",
    normalize: norm,
    topics: ["work"],
    intervalMs: 2_000,
  });
  const release = handle.retain();

  // The initial retain read loads and its settled kick arms the routine 2s
  // poll.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r5-k-e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(clock.pendingTimers, 1);

  // A fresh SSE-driven kick is in flight (call 1) when sign-out wipes.
  store.invalidateTopics("work");
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].headers["cache-control"], "no-cache");

  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(handle.snapshot().data, null);
  assert.equal(clock.pendingTimers, 0, "the wipe clears the armed routine poll and arms no tick");
  assert.equal(cf.calls[1].signal.aborted, true, "the in-flight kick read is aborted");

  // The aborted kick's fetch settles with AbortError; its `.finally` must
  // not re-arm schedulePoll while the store is suspended.
  cf.reject(1, abortError());
  await flush();
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 0, "the cancelled kick settlement re-arms no timer");

  // Far past the 2s cadence (and the production 5s fast poll): zero new
  // fetches and the wiped data stays null.
  clock.advance(60_000);
  assert.equal(cf.calls.length, 2, "no poll/kick is re-armed after the cancelled kick settles");
  assert.equal(handle.snapshot().data, null);
  assert.equal(handle.snapshot().status, "idle");

  release();
  store.dispose();
});

test("R5 ADT: an in-flight pollTick() cancelled by sign-out settles without re-arming the poll loop", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const handle = store.register<{ n: number }>({
    url: "/api/r5-poll-cancel",
    normalize: norm,
    intervalMs: 2_000,
  });
  const release = handle.retain();

  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r5-p-e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(clock.pendingTimers, 1, "the settled retain read armed the 2s poll");

  // Fire the routine poll timer: pollTick starts call 1 and leaves it pending.
  clock.advance(2_000);
  assert.equal(cf.calls.length, 2, "the cadence timer invokes pollTick");
  assert.equal(cf.calls[1].headers["cache-control"], "max-age=1");
  assert.equal(clock.pendingTimers, 0, "the fired timer cleared its slot; the poll is in flight");

  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(handle.snapshot().data, null);
  assert.equal(cf.calls[1].signal.aborted, true);
  assert.equal(clock.pendingTimers, 0);

  // The aborted poll settles; pollTick's post-await re-arm is gated by the
  // suspended state.
  cf.reject(1, abortError());
  await flush();
  await flush();
  await flush();
  assert.equal(clock.pendingTimers, 0, "the cancelled pollTick post-await re-arm is gated");

  clock.advance(60_000);
  assert.equal(cf.calls.length, 2, "advancing past every cadence starts no new poll");
  assert.equal(handle.snapshot().data, null);

  release();
  store.dispose();
});

test("R5 ADT: suspended retain boundary — late child retain stays silent; release-all then fresh retain recovers with recorded visibility", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const home = store.register<{ n: number }>({
    url: "/api/r5-boundary-home",
    normalize: norm,
    intervalMs: 1_000,
  });
  const gate = store.register<{ n: number }>({
    url: "/api/r5-boundary-gate",
    normalize: norm,
    intervalMs: 1_000,
  });

  // Home mounts and loads; its settled kick arms the 1s fast poll.
  const releaseHome = home.retain();
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 11 }, { ETag: "r5-h-e1" }));
  await flush();
  await flush();
  assert.deepEqual(home.snapshot().data, { n: 11 });
  assert.equal(clock.pendingTimers, 1);

  // Sign-out wipe while Home stays retained: the store enters suspension.
  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(home.snapshot().data, null);
  assert.equal(clock.pendingTimers, 0);

  // Visibility and SSE transitions while suspended only RECORD state; they
  // must not kick reads or arm cadence.
  store.setVisibility(false);
  assert.equal(store.isVisible, false);
  store.setVisibility(true);
  assert.equal(store.isVisible, true, "the real tab visibility is recorded while suspended");
  store.setSseConnected(true);
  assert.equal(store.isSseConnected, true, "the SSE state is recorded while suspended");
  store.setSseConnected(false);
  store.configureCadence("/api/r5-boundary-home", { intervalMs: 1_000 });
  assert.equal(clock.pendingTimers, 0, "configureCadence does not re-arm while suspended");
  assert.equal(cf.calls.length, 1, "the suspended SSE reconnect starts no fetch");

  const suspendedRefresh = await home.refresh();
  assert.equal(suspendedRefresh, null, "refresh() while suspended returns the wiped data");
  assert.equal(cf.calls.length, 1, "suspended refresh issues no network read");

  // Mid-unmount: the old signed-out shell still holds Home (refcount 1,
  // registry total 1 > 0). A late child view retaining the second URL must
  // keep the store suspended and its first-claim kick must be gated to zero
  // fetches.
  const releaseGate = gate.retain();
  assert.equal(store.isSuspended, true, "prevTotal > 0 keeps suspension for the late child retain");
  assert.equal(cf.calls.length, 1, "the late child retain's first kick issues zero fetches");
  assert.equal(clock.pendingTimers, 0);
  assert.equal(gate.snapshot().data, null);

  // React finishes unmounting the whole signed-out shell: every claim drops.
  releaseHome();
  releaseGate();
  assert.equal(clock.pendingTimers, 0);

  // A brand-new authenticated session mounts (including loopback no-token
  // re-login): the first retain with registry totalRefcount === 0 clears
  // suspension and the first-claim kick fetches fresh data.
  const releaseHome2 = home.retain();
  assert.equal(store.isSuspended, false, "retain at total refcount 0 exits suspension");
  assert.equal(store.isVisible, true, "recovery honors the visibility recorded while suspended");
  assert.equal(cf.calls.length, 2, "the fresh-session retain starts exactly one fetch");
  assert.equal(cf.calls[1].headers["cache-control"], "max-age=1", "the retain kick is a routine read");

  cf.resolve(1, new FakeResponse(200, { n: 22 }, { ETag: "r5-h-e2" }));
  await flush();
  await flush();
  assert.deepEqual(home.snapshot().data, { n: 22 });
  assert.equal(home.snapshot().etag, "r5-h-e2");
  assert.equal(clock.pendingTimers, 1, "the settled recovery read re-arms the poll loop");

  // The recorded isVisible === true (and SSE disconnected) selects the fast
  // 1s cadence rather than the 60s hidden cadence.
  clock.advance(999);
  assert.equal(cf.calls.length, 2, "the fast cadence has not fired at 999ms");
  clock.advance(1);
  assert.equal(cf.calls.length, 3, "the fast poll fires at the recorded visible cadence");

  cf.resolve(2, new FakeResponse(200, { n: 23 }));
  await flush();
  await flush();
  assert.deepEqual(home.snapshot().data, { n: 23 });

  releaseHome2();
  store.dispose();
});

test("R5 ADT: resume() and resetData({ revalidate: true }) clear suspension and revalidate cleanly", async () => {
  // Phase A: explicit resume() while the signed-out consumer is still held.
  {
    const clock = new ManualClock();
    const cf = new ControlledFetch();
    const store = makeStore(cf, clock);
    const handle = store.register<{ n: number }>({
      url: "/api/r5-resume",
      normalize: norm,
      intervalMs: 1_000,
    });
    const release = handle.retain();

    cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r5-resume-e1" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 1 });
    assert.equal(clock.pendingTimers, 1);

    store.resetData({ revalidate: false });
    assert.equal(store.isSuspended, true);
    assert.equal(clock.pendingTimers, 0);
    assert.equal(cf.calls.length, 1);

    // resume() clears suspension and immediately fresh-kicks every held entry.
    store.resume();
    assert.equal(store.isSuspended, false);
    assert.equal(cf.calls.length, 2, "resume() starts one fresh revalidation");
    assert.equal(cf.calls[1].headers["cache-control"], "no-cache");

    cf.resolve(1, new FakeResponse(200, { n: 7 }, { ETag: "r5-resume-e7" }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 7 });
    assert.equal(handle.snapshot().etag, "r5-resume-e7");
    assert.equal(clock.pendingTimers, 1, "the resumed read re-arms the poll loop");

    // resume() is a no-op once active (no duplicate kick).
    store.resume();
    assert.equal(cf.calls.length, 2);

    release();
    store.dispose();
  }

  // Phase B: a later credential-update epoch (revalidate: true) clears the
  // suspension left by the sign-out and arms the deferred 0ms fresh read.
  {
    const clock = new ManualClock();
    const cf = new ControlledFetch();
    const store = makeStore(cf, clock);
    const handle = store.register<{ n: number }>({
      url: "/api/r5-revalidate-true",
      normalize: norm,
      intervalMs: 1_000,
    });
    const release = handle.retain();

    cf.resolve(0, new FakeResponse(200, { n: 1 }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 1 });
    assert.equal(clock.pendingTimers, 1);

    store.resetData({ revalidate: false });
    assert.equal(store.isSuspended, true);
    assert.equal(clock.pendingTimers, 0);

    store.resetData({ revalidate: true });
    assert.equal(store.isSuspended, false, "a revalidating epoch exits suspension");
    assert.equal(clock.pendingTimers, 1, "the revalidating epoch arms exactly one 0ms timer");
    assert.equal(cf.calls.length, 1, "reset itself starts no fetch");

    clock.advance(0);
    assert.equal(cf.calls.length, 2, "the 0ms tick fires the trailing fresh read");
    assert.equal(cf.calls[1].headers["cache-control"], "no-cache");

    cf.resolve(1, new FakeResponse(200, { n: 9 }));
    await flush();
    await flush();
    assert.deepEqual(handle.snapshot().data, { n: 9 });
    assert.equal(clock.pendingTimers, 1);

    release();
    store.dispose();
  }
});

// ---- R5 E2E: the visibility-return leg through the REAL bridge -----------

interface R5VisibilityEnv {
  env: R3IntegrationEnv;
  doc: EventTarget & { visibilityState: string };
  appStore: ResourceStore;
}

/** Build the hidden-tab visibility scenario on the real api.ts singleton and
 *  a real evaluation of appStore.ts. The shared R3 harness already imported
 *  api/appStore without a global `document` (plain Node), so the canonical
 *  bridge installed no visibilitychange listener. We install a minimal
 *  document and load the REAL appStore module through a cache-busting URL:
 *  its bridge runs the exact appStore.ts wiring against that document while
 *  sharing the cached api.ts / live / reads singletons and the cookie-200
 *  /api/home fetch router. */
async function getR5VisibilityEnv(): Promise<R5VisibilityEnv> {
  const env = await getR3IntegrationEnv();
  const doc = new EventTarget() as EventTarget & { visibilityState: string };
  Object.defineProperty(doc, "visibilityState", {
    value: "visible",
    configurable: true,
    writable: true,
  });
  (globalThis as Record<string, unknown>).document = doc;
  const appStoreUrl = new URL("../src/appStore.ts", import.meta.url);
  appStoreUrl.searchParams.set("r5", "visibility");
  const r5Module = (await import(appStoreUrl.href)) as typeof import("../src/appStore.ts");
  return { env, doc, appStore: r5Module.appStore };
}

test("R5 ADT E2E: hidden tab -> cross-tab signed_out -> visibility visible before cleanup keeps Home null with zero post-wipe fetches", async () => {
  const { env, doc, appStore } = await getR5VisibilityEnv();
  const { api, win, HOME_URL, realWait } = env;

  // The tab is hidden before the sign-out (the Codex ordering).
  doc.visibilityState = "hidden";
  doc.dispatchEvent(new Event("visibilitychange"));
  assert.equal(appStore.isVisible, false);

  env.resetHomeCalls();
  // An authenticated session (the mock /api/home answers 200 with the Home
  // fixture, standing in for the still-valid device cookie in production).
  api.setServeToken("r5-vis-cross-tab-token");

  const releaseHome = appStore.retain(HOME_URL);
  try {
    const deadline = Date.now() + 3_000;
    while (appStore.getSnapshot(HOME_URL).data === null) {
      if (Date.now() > deadline) throw new Error("R5 visibility harness: Home fixture never folded");
      await realWait(10);
    }
    assert.ok(appStore.getSnapshot(HOME_URL).data !== null, "pre-sign-out Home loads the fixture");
    // Settle the retain read's finally and let the hidden 60s poll arm on a
    // REAL timer.
    await flush();
    await realWait(60);
    assert.equal(appStore.isVisible, false, "the hidden visibility value is recorded");
    const homeBefore = env.homeCalls.length;
    assert.ok(homeBefore >= 1, "the retained Home fetched at least once before sign-out");

    // Exact cross-tab sign-out event delivered to this tab while Home is
    // still retained (React's sign-out cleanup is delayed).
    const event = new Event("storage");
    Object.defineProperty(event, "key", { value: "spawn.serve.token" });
    Object.defineProperty(event, "newValue", { value: null });
    Object.defineProperty(event, "oldValue", { value: "r5-vis-cross-tab-token" });
    win.dispatchEvent(event);

    assert.equal(api.live.status.state, "idle", "the storage handler stops SSE first");
    assert.equal(appStore.isSuspended, true, "the signed_out epoch suspends the real appStore");
    assert.equal(appStore.getSnapshot(HOME_URL).data, null, "the signed-out wipe is synchronous");
    assert.equal(env.homeCalls.length, homeBefore, "the storage dispatch starts no Home read");

    // THE Codex R4 residual trigger: the user returns to the tab BEFORE
    // React releases Home. The real bridge must record visible but the
    // suspended ADT must suppress the immediate fresh kick.
    doc.visibilityState = "visible";
    doc.dispatchEvent(new Event("visibilitychange"));
    assert.equal(appStore.isVisible, true, "real tab visibility is preserved on the TokenGate");
    assert.equal(appStore.isSuspended, true, "visibility return does not exit suspension");

    // Drain real timers and microtasks well past any immediate kick; the
    // forbidden visibility kick would have issued its /api/home fetch
    // synchronously inside the dispatch and repopulated after settling.
    await flush();
    await realWait(250);
    assert.equal(
      env.homeCalls.length,
      homeBefore,
      "zero post-wipe Home fetches after visibility returns to visible",
    );
    assert.equal(
      appStore.getSnapshot(HOME_URL).data,
      null,
      "Home snapshot stays null while still retained after the visibility return",
    );

    // Only now does React unmount and release the Home consumer.
    releaseHome();
    await flush();
    await realWait(120);
    assert.equal(env.homeCalls.length, homeBefore, "zero Home fetches after the late release");
    assert.equal(
      appStore.getSnapshot(HOME_URL).data,
      null,
      "Home snapshot stays null after the late release",
    );
    assert.equal(appStore.isSuspended, true, "a plain release does not clear suspension");
  } finally {
    releaseHome();
    appStore.dispose();
    api.live.stop();
    await realWait(40);
  }
});

// ---- R6 Round-6 ultra-minimal closure: re-entrant loading subscriber and
//      cancelled pollTick settling after resume ---------------------------
//
// Codex R5's sole remaining P1: `kick()` publishes the synchronous
// `"loading"` snapshot via `bump()` BEFORE starting the read. A snapshot
// subscriber that signs out / disposes / releases re-entrantly inside that
// notification used to let kick fall through to `readEntryOutcome`, so the
// re-entrant sign-out still started the cookie-authenticated Home read. R6
// re-checks the ADT/refcount immediately after the loading bump and teaches
// `readEntryOutcome`/`commitMutation` the explicit `suspended` outcome.
// Codex R5 P2-1: a cancelled routine `pollTick()` whose read settles only
// AFTER `resume()` started the recovery fresh read used to pass the old
// post-await re-arm gate (suspended cleared, timer slot free) and install a
// competing 5s poll timer while the recovery read was still in flight. R6
// gates re-arming on the settled outcome and on the active-read/burst slots.

/** Run one re-entrant loading-bump scenario against a fresh manual store and
 *  return the pieces the assertions need. The listener performs `action` the
 *  first time the Home entry publishes `status === "loading"` (the exact
 *  synchronous notification inside `kick()`). */
function r6ReentrantLoadingStore(
  action: (store: ResourceStore, url: string) => void,
): {
  clock: ManualClock;
  cf: ControlledFetch;
  store: ResourceStore;
  handle: ResourceHandle<{ n: number }>;
  reentered: () => boolean;
  release: () => void;
  unsubscribe: () => void;
} {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const url = "/api/r6-reentrant-loading";
  const handle = store.register<{ n: number }>({ url, normalize: norm, intervalMs: 5_000 });
  let reentered = false;
  const unsubscribe = store.subscribe(() => {
    if (!reentered && handle.snapshot().status === "loading") {
      reentered = true;
      action(store, url);
    }
  });
  const release = handle.retain();
  return { clock, cf, store, handle, reentered: () => reentered, release, unsubscribe };
}

test("R6 P1 unit: resetData({ revalidate: false }) inside the loading bump aborts kick with zero fetches/timers", async () => {
  const env = r6ReentrantLoadingStore((store) => {
    store.resetData({ revalidate: false });
  });
  const { clock, cf, store, handle } = env;

  assert.equal(env.reentered(), true, "the loading-bump subscriber ran synchronously inside retain()");
  assert.equal(cf.calls.length, 0, "kick must abort right after the loading bump: zero reads issued");
  assert.equal(clock.pendingTimers, 0, "no poll timer is armed by the aborted kick");
  assert.equal(store.isSuspended, true, "the re-entrant sign-out enters the suspended ADT");
  assert.equal(handle.snapshot().data, null, "the re-entrant wipe leaves data null");
  assert.equal(handle.snapshot().status, "idle");

  // Drain microtasks and advance far past the 5s cadence: no read ever starts.
  await flush();
  await flush();
  clock.advance(60_000);
  assert.equal(cf.calls.length, 0, "no read is started after the re-entrant sign-out");
  assert.equal(clock.pendingTimers, 0);
  assert.equal(handle.snapshot().data, null);

  env.unsubscribe();
  env.release();
  store.dispose();
});

test("R6 P1 unit: dispose() inside the loading bump aborts kick with zero fetches/timers", async () => {
  const env = r6ReentrantLoadingStore((store) => {
    store.dispose();
  });
  const { clock, cf, store } = env;

  assert.equal(env.reentered(), true);
  assert.equal(cf.calls.length, 0, "dispose during the loading notification prevents the kick read");
  assert.equal(clock.pendingTimers, 0);
  assert.doesNotThrow(() => store.dispose(), "dispose is idempotent");

  env.unsubscribe();
  env.release();
});

test("R6 P1 unit: release() of the last claim inside the loading bump aborts kick with zero fetches/timers", async () => {
  const env = r6ReentrantLoadingStore((store, url) => {
    store.release(url);
  });
  const { clock, cf, store, handle } = env;

  assert.equal(env.reentered(), true);
  assert.equal(cf.calls.length, 0, "releasing the last claim during the loading notification prevents the kick read");
  assert.equal(clock.pendingTimers, 0);
  assert.equal(handle.snapshot().data, null);

  await flush();
  clock.advance(60_000);
  assert.equal(cf.calls.length, 0, "a refcount-zero entry never starts the aborted kick read");
  assert.equal(clock.pendingTimers, 0);

  env.unsubscribe();
  env.release();
  store.dispose();
});

test("R6 commit: commitMutation suspended mid-read rejects AbortError and starts no hand-off read", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const url = "/api/r6-commit-suspended";
  const handle = store.register<{ n: number }>({ url, normalize: norm, intervalMs: 1_000 });
  const release = handle.retain();

  // The initial load settles and arms the routine poll.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r6-c-e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(clock.pendingTimers, 1);

  // A pending optimistic overlay and its fresh quiet reconciliation read.
  const id = store.applyOptimistic(
    url,
    (data) => ({ n: (data as { n: number }).n + 10 }),
    { id: "r6-commit-op" },
  );
  assert.equal(id, "r6-commit-op");
  assert.deepEqual(handle.snapshot().data, { n: 11 });

  const commit = store.commitMutation(id);
  assert.equal(cf.calls.length, 2, "the commit starts exactly one fresh read");
  assert.equal(cf.calls[1].headers["cache-control"], "no-cache");

  // Attach the rejection expectation before the controlled read settles.
  const commitRejects = assert.rejects(
    commit,
    (error: unknown) => error instanceof DOMException && error.name === "AbortError",
  );

  // The sign-out wipe suspends the store and aborts the commit read mid-flight.
  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(cf.calls[1].signal.aborted, true, "the wipe aborts the commit controller");
  assert.equal(clock.pendingTimers, 0, "the wipe clears the armed routine poll");

  // The cancelled commit read settles with AbortError; the new `suspended`
  // outcome must drive the hand-off loop to an immediate AbortError throw
  // instead of joining/starting another read or resolving after the wipe
  // dropped the captured record.
  cf.reject(1, abortError());
  await commitRejects;
  await flush();
  await flush();

  assert.equal(cf.calls.length, 2, "the suspended hand-off starts no replacement read");
  assert.equal(clock.pendingTimers, 0);
  assert.equal(handle.snapshot().data, null, "the wipe removed the overlay and server data");
  assert.equal(handle.snapshot().optimistic, false);
  assert.equal(handle.snapshot().status, "idle");

  release();
  store.dispose();
});

test("R6 P2-1: cancelled pollTick settling after resume recovery read arms no competing timer", async () => {
  const clock = new ManualClock();
  const cf = new ControlledFetch();
  const store = makeStore(cf, clock);
  const url = "/api/r6-p2-poll-resume";
  const handle = store.register<{ n: number }>({ url, normalize: norm, intervalMs: 5_000 });
  const release = handle.retain();

  // Initial load settles and arms the production-shaped 5s fast poll.
  assert.equal(cf.calls.length, 1);
  cf.resolve(0, new FakeResponse(200, { n: 1 }, { ETag: "r6-p2-e1" }));
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 1 });
  assert.equal(clock.pendingTimers, 1);

  // Fire the 5s poll: pollTick starts the routine max-age read (call 1), left
  // pending; the fired timer cleared its slot.
  clock.advance(5_000);
  assert.equal(cf.calls.length, 2);
  assert.equal(cf.calls[1].headers["cache-control"], "max-age=1");
  assert.equal(clock.pendingTimers, 0);

  // Sign-out cancels the poll and enters suspension.
  store.resetData({ revalidate: false });
  assert.equal(store.isSuspended, true);
  assert.equal(cf.calls[1].signal.aborted, true);
  assert.equal(clock.pendingTimers, 0);

  // A fresh session resumes BEFORE the cancelled poll settles: resume() starts
  // the recovery fresh read (call 2), still pending.
  store.resume();
  assert.equal(store.isSuspended, false);
  assert.equal(cf.calls.length, 3, "resume() starts exactly one recovery read");
  assert.equal(cf.calls[2].headers["cache-control"], "no-cache");
  assert.equal(clock.pendingTimers, 0, "the recovery read is pending: no poll timer yet");

  // The cancelled poll's late settlement arrives only now (a 200 that wins
  // the fetch race but loses the per-entry epoch). It must be reported
  // superseded and must NOT re-arm a competing 5s timer while call 2 owns the
  // active-read slot.
  cf.resolve(1, new FakeResponse(200, { n: 999 }, { ETag: "r6-p2-stale" }));
  await flush();
  await flush();
  await flush();

  assert.equal(clock.pendingTimers, 0, "the stale pollTick settlement arms no competing timer while recovery is pending");
  assert.equal(cf.calls.length, 3, "the stale poll settlement starts no new read");
  assert.equal(handle.snapshot().data, null, "the stale poll answer must not fold over the wiped snapshot");

  // The recovery read completes and its settle path arms the single legitimate
  // 5s poll exactly once.
  cf.resolve(2, new FakeResponse(200, { n: 7 }, { ETag: "r6-p2-e7" }));
  await flush();
  await flush();
  await flush();
  assert.deepEqual(handle.snapshot().data, { n: 7 });
  assert.equal(handle.snapshot().etag, "r6-p2-e7");
  assert.equal(clock.pendingTimers, 1, "recovery completion arms the one legitimate 5s poll");

  // The armed timer follows the 5s cadence: no fire at 4999ms, one poll at
  // 5000ms.
  clock.advance(4_999);
  assert.equal(cf.calls.length, 3);
  clock.advance(1);
  assert.equal(cf.calls.length, 4, "the legitimate poll fires at the 5s cadence");
  assert.equal(cf.calls[3].headers["cache-control"], "max-age=1");
  cf.resolve(3, new FakeResponse(200, { n: 8 }));
  await flush();
  await flush();

  release();
  store.dispose();
});

test("R6 P1 E2E: real appStore loading subscriber dispatches cross-tab signed_out re-entrantly -> zero Home requests", async () => {
  const env = await getR3IntegrationEnv();
  const { api, win, HOME_URL, realWait } = env;

  // A fresh minimal document and a cache-busted REAL appStore evaluation:
  // its own ResourceStore singleton + bridge, sharing the cached api.ts /
  // `reads` Validated / cookie-200 /api/home fetch router.
  const doc = new EventTarget() as EventTarget & { visibilityState: string };
  Object.defineProperty(doc, "visibilityState", {
    value: "visible",
    configurable: true,
    writable: true,
  });
  (globalThis as Record<string, unknown>).document = doc;

  // A non-null token advances an "updated" epoch, which clears the shared
  // Validated kept map and the sessionStorage Home seed BEFORE the R6
  // appStore module evaluates `peekHome()`; the fresh Home entry therefore
  // registers idle and its first retain publishes the `"loading"` bump. The
  // mock /api/home router answers 200 with the Home fixture for any request
  // (standing in for the still-valid device cookie).
  api.setServeToken("r6-p1-reentrant-token");
  env.resetHomeCalls();

  const appStoreUrl = new URL("../src/appStore.ts", import.meta.url);
  appStoreUrl.searchParams.set("r6", "p1-reentrant");
  const r6Module = (await import(appStoreUrl.href)) as typeof import("../src/appStore.ts");
  const appStore = r6Module.appStore;

  let signOutDispatched = false;
  const unsubscribe = appStore.subscribe(() => {
    const snap = appStore.getSnapshot(HOME_URL);
    if (!signOutDispatched && snap.status === "loading") {
      signOutDispatched = true;
      // The exact cross-tab sign-out event the browser delivers, dispatched
      // RE-ENTRANTLY from inside the store's synchronous loading notification
      // — the Codex R5 sole-P1 ordering.
      const event = new Event("storage");
      Object.defineProperty(event, "key", { value: "spawn.serve.token" });
      Object.defineProperty(event, "newValue", { value: null });
      Object.defineProperty(event, "oldValue", { value: "r6-p1-reentrant-token" });
      win.dispatchEvent(event);
    }
  });

  const homeBefore = env.homeCalls.length;
  const releaseHome = appStore.retain(HOME_URL);
  try {
    assert.equal(signOutDispatched, true, "the loading subscriber fired and dispatched sign-out re-entrantly");
    assert.equal(appStore.isSuspended, true, "the re-entrant signed_out epoch suspends the real appStore");
    assert.equal(appStore.getSnapshot(HOME_URL).data, null, "the wiped Home snapshot stays null");
    assert.equal(
      env.homeCalls.length,
      homeBefore,
      "ZERO /api/home requests: kick aborts immediately after the loading bump",
    );

    // Drain real microtasks and timers well past any 0ms tick. The forbidden
    // read in the unfixed code is issued synchronously inside retain() and
    // would already have incremented homeCalls above.
    await flush();
    await realWait(300);
    assert.equal(env.homeCalls.length, homeBefore, "zero Home fetches after draining real timers");
    assert.equal(appStore.getSnapshot(HOME_URL).data, null, "Home snapshot stays null after the timer drain");
    assert.equal(appStore.isSuspended, true, "the store remains suspended with the Home consumer retained");
  } finally {
    unsubscribe();
    releaseHome();
    appStore.dispose();
    api.live.stop();
    await realWait(40);
  }
});

// ---------------------------------------------------------------------------
// Issue #484 item 7 — real React 19 DOM-behavior teeth. The MiniDom below is
// the same small tree harness as agentsConsoleRendered.test.ts (nodes,
// attributes, listeners and capture-then-bubble event dispatch), extended
// with Element.closest() and a matcher that also reads bare attribute
// selectors and single-quoted values (the triage interactive-activation
// selector `button, a, ..., [role='button'], [contenteditable='true']`
// needs both). No layout/CSS/parser; react-dom's createRoot renders into it.
// ---------------------------------------------------------------------------

type MiniListener = (event: MiniEvent) => void;

interface MiniEvent {
  type: string;
  target: MiniElement;
  bubbles: boolean;
  cancelable: boolean;
  defaultPrevented: boolean;
  timeStamp: number;
  preventDefault(): void;
  stopPropagation(): void;
  [field: string]: unknown;
}

class MiniEventTarget {
  #listeners = new Map<string, Set<MiniListener>>();

  addEventListener(type: string, listener: MiniListener, options?: boolean | { capture?: boolean }): void {
    const key = `${type}:${typeof options === "boolean" ? options : Boolean(options?.capture)}`;
    const set = this.#listeners.get(key) ?? new Set<MiniListener>();
    set.add(listener);
    this.#listeners.set(key, set);
  }

  removeEventListener(type: string, listener: MiniListener, options?: boolean | { capture?: boolean }): void {
    const key = `${type}:${typeof options === "boolean" ? options : Boolean(options?.capture)}`;
    this.#listeners.get(key)?.delete(listener);
  }

  deliver(event: MiniEvent, capture: boolean): void {
    for (const listener of [...(this.#listeners.get(`${event.type}:${capture}`) ?? [])]) {
      listener(event);
    }
  }
}

class MiniNode extends MiniEventTarget {
  nodeType: number;
  nodeName: string;
  ownerDocument: MiniDocument | null;
  parentNode: MiniNode | null = null;
  childNodes: MiniNode[] = [];

  constructor(nodeType: number, nodeName: string, ownerDocument: MiniDocument | null) {
    super();
    this.nodeType = nodeType;
    this.nodeName = nodeName;
    this.ownerDocument = ownerDocument;
  }

  get isConnected(): boolean {
    let node: MiniNode = this;
    while (node.parentNode) node = node.parentNode;
    return node.nodeType === 9;
  }

  appendChild<T extends MiniNode>(child: T): T {
    return this.insertBefore(child, null);
  }

  insertBefore<T extends MiniNode>(child: T, before: MiniNode | null): T {
    child.parentNode?.removeChild(child);
    const at = before === null ? this.childNodes.length : this.childNodes.indexOf(before);
    if (at < 0) throw new Error("insertBefore: the reference node is not a child");
    this.childNodes.splice(at, 0, child);
    child.parentNode = this;
    return child;
  }

  removeChild<T extends MiniNode>(child: T): T {
    const at = this.childNodes.indexOf(child);
    if (at < 0) throw new Error("removeChild: not a child");
    this.childNodes.splice(at, 1);
    child.parentNode = null;
    return child;
  }

  get textContent(): string {
    return this.childNodes.map((child) => child.textContent).join("");
  }

  // react-dom's commit phase writes `textContent` (e.g. clearing a host
  // node before a text commit); without this setter the assignment throws
  // "only a getter" and aborts the whole root commit.
  set textContent(text: string) {
    for (const child of [...this.childNodes]) this.removeChild(child);
    if (text && this.ownerDocument) this.appendChild(this.ownerDocument.createTextNode(text));
  }
}

class MiniText extends MiniNode {
  nodeValue: string;

  constructor(text: string, ownerDocument: MiniDocument) {
    super(3, "#text", ownerDocument);
    this.nodeValue = text;
  }

  override get textContent(): string {
    return this.nodeValue;
  }

  override set textContent(text: string) {
    this.nodeValue = text;
  }
}

const MINI_HTML_NAMESPACE = "http://www.w3.org/1999/xhtml";

/** Match the small selector dialect the framework views and the triage guard
 * use: comma lists, optional tag, and `[attr]` / `[attr="v"]` /
 * `[attr='v']` / `[attr~="v"]`. The stricter `selectorMatcher` used by
 * MiniDocument.querySelectorAll stays the react-dom style-lookup path. */
function miniMatchesSelector(element: MiniElement, selector: string): boolean {
  return selector.split(",").some((rawAlternative) => {
    const alternative = rawAlternative.trim();
    const shape = /^([a-zA-Z0-9-]+)?((?:\[[^\]]+\])*)$/.exec(alternative);
    if (!shape) throw new Error(`miniDom: unsupported selector ${selector}`);
    const tag = shape[1];
    if (tag && element.nodeName !== tag.toUpperCase()) return false;
    const predicates = [...shape[2].matchAll(
      /\[([a-zA-Z-]+)(?:([~^$*|]?=)(?:"([^"]*)"|'([^']*)'|([^\]'"]+)))?\]/g,
    )];
    for (const predicate of predicates) {
      const name = predicate[1];
      const operator = predicate[2] ?? "";
      const wanted = predicate[3] ?? predicate[4] ?? predicate[5] ?? "";
      const value = element.getAttribute(name);
      if (value === null) return false;
      if (operator === "") continue;
      if (operator === "=") {
        if (value !== wanted) return false;
      } else if (operator === "~=") {
        if (!value.split(/\s+/).includes(wanted)) return false;
      } else {
        throw new Error(`miniDom: unsupported selector operator ${operator} in ${selector}`);
      }
    }
    return true;
  });
}

class MiniElement extends MiniNode {
  tagName: string;
  namespaceURI: string;
  style: Record<string, unknown> = {};
  #attributes = new Map<string, string>();
  onclick: unknown = null;
  value?: string;
  isContentEditable = false;

  constructor(tag: string, namespaceURI: string, ownerDocument: MiniDocument) {
    super(1, namespaceURI === MINI_HTML_NAMESPACE ? tag.toUpperCase() : tag, ownerDocument);
    this.tagName = this.nodeName;
    this.namespaceURI = namespaceURI;
  }

  setAttribute(name: string, value: unknown): void {
    this.#attributes.set(name, String(value));
  }

  setAttributeNS(_namespace: string | null, name: string, value: unknown): void {
    this.setAttribute(name, value);
  }

  getAttribute(name: string): string | null {
    return this.#attributes.get(name) ?? null;
  }

  hasAttribute(name: string): boolean {
    return this.#attributes.has(name);
  }

  removeAttribute(name: string): void {
    this.#attributes.delete(name);
  }

  get dataset(): Record<string, string> {
    const data: Record<string, string> = {};
    for (const [name, value] of this.#attributes) {
      if (!name.startsWith("data-")) continue;
      data[name.slice(5).replace(/-([a-z])/g, (_, letter: string) => letter.toUpperCase())] = value;
    }
    return data;
  }

  focus(): void {
    if (this.ownerDocument) this.ownerDocument.activeElement = this;
  }

  blur(): void {
    if (this.ownerDocument?.activeElement === this) {
      this.ownerDocument.activeElement = this.ownerDocument.body;
    }
  }

  /** Browser `closest`: this element first, then ancestors; null at the root. */
  closest(selector: string): MiniElement | null {
    for (let node: MiniNode | null = this; node instanceof MiniElement; node = node.parentNode) {
      if (miniMatchesSelector(node, selector)) return node;
    }
    return null;
  }

  findAll(accept: (element: MiniElement) => boolean): MiniElement[] {
    const found: MiniElement[] = [];
    const walk = (node: MiniNode) => {
      for (const child of node.childNodes) {
        if (child instanceof MiniElement) {
          if (accept(child)) found.push(child);
          walk(child);
        }
      }
    };
    walk(this);
    return found;
  }
}

function descendantElements(root: MiniNode): MiniElement[] {
  const found: MiniElement[] = [];
  const walk = (node: MiniNode) => {
    for (const child of node.childNodes) {
      if (child instanceof MiniElement) {
        found.push(child);
        walk(child);
      }
    }
  };
  walk(root);
  return found;
}

/** The selectors react-dom looks its hoisted `<style>` elements up with. */
function selectorMatcher(selector: string): (element: MiniElement) => boolean {
  const alternatives = selector.split(",").map((part) => {
    const shape = /^([a-z]+)((?:\[[a-z-]+(?:~?="[^"]*")?\])*)$/.exec(part.trim());
    if (!shape) throw new Error(`miniDom: unsupported selector ${selector}`);
    const tests = [...shape[2].matchAll(/\[([a-z-]+)(?:(~?=)"([^"]*)")?\]/g)].map(
      ([, name, operator, wanted]) =>
        (element: MiniElement) => {
          const value = element.getAttribute(name);
          if (value === null) return false;
          if (operator === undefined) return true;
          return operator === "=" ? value === wanted : value.split(/\s+/).includes(wanted);
        },
    );
    return (element: MiniElement) =>
      element.nodeName === shape[1].toUpperCase() && tests.every((test) => test(element));
  });
  return (element) => alternatives.some((matches) => matches(element));
}

class MiniDocument extends MiniNode {
  documentElement: MiniElement;
  head: MiniElement;
  body: MiniElement;
  activeElement: MiniElement;
  defaultView: MiniWindow | null = null;
  visibilityState = "visible";
  hidden = false;
  oninput: unknown = null;

  constructor() {
    super(9, "#document", null);
    this.documentElement = this.appendChild(this.createElement("html"));
    this.head = this.documentElement.appendChild(this.createElement("head"));
    this.body = this.documentElement.appendChild(this.createElement("body"));
    this.activeElement = this.body;
  }

  createElement(tag: string): MiniElement {
    return new MiniElement(tag, MINI_HTML_NAMESPACE, this);
  }

  createElementNS(namespaceURI: string, tag: string): MiniElement {
    return new MiniElement(tag, namespaceURI, this);
  }

  createTextNode(text: string): MiniText {
    return new MiniText(text, this);
  }

  querySelectorAll(selector: string): MiniElement[] {
    return descendantElements(this).filter(selectorMatcher(selector));
  }

  querySelector(selector: string): MiniElement | null {
    return this.querySelectorAll(selector)[0] ?? null;
  }
}

class MiniStorage {
  #items = new Map<string, string>();
  getItem(key: string): string | null {
    return this.#items.get(key) ?? null;
  }
  setItem(key: string, value: string): void {
    this.#items.set(key, String(value));
  }
  removeItem(key: string): void {
    this.#items.delete(key);
  }
}

class MiniWindow extends MiniEventTarget {
  document: MiniDocument;
  event: MiniEvent | undefined = undefined;
  HTMLIFrameElement = class HTMLIFrameElement {};
  CompositionEvent = class CompositionEvent {};
  location = { href: "http://w6.test/", search: "", hash: "" };
  history = { replaceState() {} };
  localStorage = new MiniStorage();
  sessionStorage = new MiniStorage();
  setTimeout = (handler: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) =>
    setTimeout(handler, ms, ...args).unref();
  setInterval = (handler: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) =>
    setInterval(handler, ms, ...args).unref();
  clearTimeout = clearTimeout;
  clearInterval = clearInterval;

  constructor(document: MiniDocument) {
    super();
    this.document = document;
    document.defaultView = this;
  }
}

function installMiniDom(): MiniWindow {
  const win = new MiniWindow(new MiniDocument());
  for (const [name, value] of Object.entries({
    window: win,
    document: win.document,
    localStorage: win.localStorage,
    sessionStorage: win.sessionStorage,
  })) {
    Object.defineProperty(globalThis, name, { value, configurable: true, writable: true });
  }
  return win;
}

/** Dispatch an event the way a browser does: capture down, bubble up, with
 * `window.event` set meanwhile. */
function miniFire(target: MiniElement, type: string, init: Record<string, unknown> = {}): MiniEvent {
  const win = target.ownerDocument?.defaultView;
  if (!win) throw new Error("miniFire: the target has no window");
  if (!target.isConnected) throw new Error(`miniFire: the ${type} target is not in the document`);
  let stopped = false;
  const event: MiniEvent = {
    type,
    target,
    bubbles: true,
    cancelable: true,
    defaultPrevented: false,
    timeStamp: performance.now(),
    preventDefault() {
      event.defaultPrevented = true;
    },
    stopPropagation() {
      stopped = true;
    },
    ...init,
  };
  const path: MiniEventTarget[] = [];
  for (let node: MiniNode | null = target; node; node = node.parentNode) path.push(node);
  path.push(win);
  win.event = event;
  try {
    for (const node of [...path].reverse()) {
      if (!stopped) node.deliver(event, true);
    }
    for (const node of path) {
      if (!stopped) node.deliver(event, false);
    }
  } finally {
    win.event = undefined;
  }
  return event;
}

/** Let React's scheduler and every queued microtask reach a standstill. */
async function miniSettle(): Promise<void> {
  for (let turn = 0; turn < 8; turn += 1) {
    await new Promise<void>((resolve) => setImmediate(resolve));
  }
}

test("#484 item 2 useKeyScrollAnchor retains the pending anchor across zero-adjustment consecutive restores", async () => {
  installMiniDom();
  const React = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { useKeyScrollAnchor } = await import("../src/framework/useKeyScrollAnchor.ts");

  let anchorApi: KeyScrollAnchorApi<number> | null = null;
  function AnchorProbe() {
    anchorApi = useKeyScrollAnchor<number>();
    return React.createElement("div");
  }

  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);
  root.render(React.createElement(AnchorProbe));
  await miniSettle();
  assert.ok(anchorApi, "the hook ran inside the real React root and published its API");
  const api = anchorApi;

  try {
    const keys = Array.from({ length: 20 }, (_, i) => i);
    // Fixed 28px rows: scrollTop 100 sits inside row 3 ([84,112)) at offset 16.
    const fixed = VirtualLayout.fixed(20, 28);
    const el = { scrollTop: 100, clientHeight: 200 } as unknown as HTMLDivElement;

    api.capture(el, keys, fixed);
    assert.equal(api.restore(el, keys, fixed), true, "first restore resolves the captured anchor");
    assert.equal(el.scrollTop, 100, "a zero-adjustment restore leaves scrollTop at 100");
    // Regression tooth for issue #484 item 2: the pre-fix hook consumed the
    // anchor on this first no-op commit, so this second consecutive restore
    // returned false and the following layout shift lost the anchor.
    assert.equal(api.restore(el, keys, fixed), true, "second consecutive no-op restore still resolves (anchor retained)");
    assert.equal(el.scrollTop, 100, "the retained anchor still holds scrollTop at 100");

    // A consecutive commit with measured variable heights: row 0 is 60px,
    // rows 1..19 are 28px, so row 3 starts at offset 116; target = 116 + 16.
    const variable = VirtualLayout.variable([60, ...Array.from({ length: 19 }, () => 28)]);
    assert.equal(api.restore(el, keys, variable), true, "the changed layout resolves the retained anchor");
    assert.equal(el.scrollTop, 132, "the retained key-3 anchor restores to 116 + 16 = 132");

    // Re-capture at the new position against the variable layout, then a
    // commit whose keys no longer contain the anchored key.
    api.capture(el, keys, variable);
    const vanishedKeys = Array.from({ length: 20 }, (_, i) => 100 + i);
    assert.equal(api.restore(el, vanishedKeys, variable), false, "a vanished anchored key resolves nothing");
    assert.equal(el.scrollTop, 132, "a vanished key leaves the current scroll position untouched");
  } finally {
    root.unmount();
    await miniSettle();
  }
});

test("#484 item 7 CausalChain gate-log click invokes onJumpGate with the exact gateAtMs", async () => {
  installMiniDom();
  const React = await import("react");
  const { createRoot } = await import("react-dom/client");
  const { CausalChain } = await import("../src/components/causal/CausalChain.tsx");

  const chain: CausalChainModel = {
    id: "chain-w6-dom",
    source: "alert",
    sourceKey: "alert:command_failed:123",
    status: "main_red",
    sessionId: "session_t",
    nodes: [
      {
        stage: "commit", id: "n-commit", title: "a1b2c3d", meta: "candidate commit",
        detail: "a1b2c3d4e5f6", atMs: 1_700_000_000_000, tone: "ok",
        excerpt: null, excerptExpanded: null, excerptTruncated: false, jump: null,
      },
      {
        stage: "checkpoint", id: "n-checkpoint", title: "gate #7", meta: "newest gated checkpoint",
        detail: null, atMs: 1_700_000_001_000, tone: "warn",
        excerpt: "checkpoint log: 861 ok / 0 fail", excerptExpanded: null,
        excerptTruncated: false, jump: null,
      },
      {
        stage: "report_revision", id: "n-report", title: "rev 3", meta: null,
        detail: "report revision 3", atMs: 1_700_000_002_000, tone: "info",
        excerpt: null, excerptExpanded: null, excerptTruncated: false, jump: null,
      },
      {
        stage: "failing_scenario", id: "n-fail", title: "command_failed:123",
        meta: "scenario command_failed exited 1", detail: "command_failed:123",
        atMs: 424_242, tone: "bad",
        excerpt: "panicked at scenario command_failed", excerptExpanded: "full bounded excerpt",
        excerptTruncated: false,
        jump: { target: "gate_log", gateAtMs: 424_242 },
      },
    ],
  };

  const jumps: number[] = [];
  const container = document.body.appendChild(document.createElement("div"));
  const root = createRoot(container as unknown as Element);
  root.render(
    React.createElement(CausalChain, {
      chain,
      onJumpGate: (gateAtMs: number | null) => {
        if (gateAtMs !== null) jumps.push(gateAtMs);
      },
    }),
  );
  await miniSettle();

  const jumpButtons = container.findAll(
    (element) => element.getAttribute("data-causal-jump") === "gate-log",
  );
  assert.equal(jumpButtons.length, 1, "the default failing-scenario inspector renders one gate-log jump");
  assert.equal(jumpButtons[0].nodeName, "BUTTON");

  miniFire(jumpButtons[0], "click", { button: 0, relatedTarget: null });
  await miniSettle();
  assert.deepEqual(jumps, [424_242], "the real React click path reports the fixture gate timestamp exactly");

  root.unmount();
  await miniSettle();
});
