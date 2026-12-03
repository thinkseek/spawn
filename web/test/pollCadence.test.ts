// Wave 6 Slice 2 — cadence unification. The legacy ad-hoc `api.ts` poll
// decided its backstop stretch inside `backstopTickSkipped`; the delete-first
// unification replaces that predicate with the pure delay helper
// `resolveSseIntervalMs` in `src/storePoll.ts`, which `useStorePoll` feeds
// into the kernel registration as `liveIntervalMs`. This file pins:
//   1. the pure truth table (LIVE_STRETCH = 4; keepInterval opts out);
//   2. the ResourceStore kernel's ManualClock-driven scheduling actually uses
//      the resolved delays (60 s plain vs 240 s stretched vs 60 s
//      keepInterval) as the SSE connection state flips and the clock advances;
//   3. the CoreLines call site's exact key / loader / constant / options pin
//      and the storePoll -> kernel wiring.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { ResourceStore } from "../src/framework/store.ts";
import { LIVE_STRETCH, resolveSseIntervalMs } from "../src/storePoll.ts";

const coreLinesSource = readFileSync(
  new URL("../src/components/scorecard/CoreLines.tsx", import.meta.url),
  "utf8",
);
const storePollSource = readFileSync(new URL("../src/storePoll.ts", import.meta.url), "utf8");
const apiSource = readFileSync(new URL("../src/api.ts", import.meta.url), "utf8");

const flush = (): Promise<void> => new Promise((resolve) => setTimeout(resolve, 0));

// ---------------------------------------------------------------------------
// Pure helper truth table
// ---------------------------------------------------------------------------

test("resolveSseIntervalMs applies the 4x stretch exactly for live topics without keepInterval", () => {
  assert.equal(LIVE_STRETCH, 4);
  // Core Lines: 60 s with the core_lines topic but keepInterval -> stays 60 s.
  assert.equal(resolveSseIntervalMs(60_000, true, true), 60_000);
  // A normal live poll at 60 s stretches to 240 s while SSE is healthy.
  assert.equal(resolveSseIntervalMs(60_000, true, false), 240_000);
  // The app default 2 s live poll stretches to 8 s.
  assert.equal(resolveSseIntervalMs(2_000, true, false), 8_000);
  // No live topics: the plain interval wins regardless of keepInterval.
  assert.equal(resolveSseIntervalMs(15_000, false, false), 15_000);
  assert.equal(resolveSseIntervalMs(15_000, false, true), 15_000);
  // keepInterval without any live topic is a no-op.
  assert.equal(resolveSseIntervalMs(4_000, false, true), 4_000);
  // The helper is pure arithmetic (no clamping or clock reads).
  assert.equal(resolveSseIntervalMs(1_000, true, false), 4_000);
});

// ---------------------------------------------------------------------------
// Manual clock that records the exact armed delay and can fire due timers.
// ---------------------------------------------------------------------------

interface RecordedTimer {
  id: number;
  cb: () => void;
  delay: number;
  at: number;
}

class RecordingClock {
  now = 0;
  private readonly timers = new Map<number, RecordedTimer>();
  private nextId = 1;

  readonly setTimer = (cb: () => void, delayMs: number): number => {
    const id = (this.nextId += 1);
    this.timers.set(id, { id, cb, delay: delayMs, at: this.now + delayMs });
    return id;
  };

  readonly clearTimer = (handle: unknown): void => {
    if (typeof handle === "number") this.timers.delete(handle);
  };

  delays(): number[] {
    return [...this.timers.values()].map((timer) => timer.delay);
  }

  /** Fire every timer due within `ms`, in due order (ManualClock semantics). */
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

function makeCadenceStore(clock: RecordingClock): ResourceStore<unknown, string> {
  return new ResourceStore<unknown, string>({
    // Custom-loader specs bypass the URL reader, but the fold reads
    // `reader.etagOf`; a null-etag stub keeps the lifecycle identical.
    reader: {
      read: async () => {
        throw new Error("the URL reader must not be used by a custom-load spec");
      },
      etagOf: () => null,
    },
    setTimer: clock.setTimer,
    clearTimer: clock.clearTimer,
    now: () => clock.now,
  });
}

test("the kernel arms the resolved plain/stretched/keepInterval delays as SSE state changes", async () => {
  const clock = new RecordingClock();
  const store = makeCadenceStore(clock);
  let coreLoads = 0;
  let liveLoads = 0;

  // CoreLines shape: 60 s backstop + core_lines + keepInterval -> live delay 60 s.
  store.register({
    key: "core-lines",
    load: async () => {
      coreLoads += 1;
    },
    topics: ["core_lines"],
    intervalMs: 60_000,
    liveIntervalMs: resolveSseIntervalMs(60_000, true, true),
  });
  const releaseCore = store.retain("core-lines");

  // A normal live poll: the same 60 s interval resolves to 240 s while healthy.
  store.register({
    key: "features",
    load: async () => {
      liveLoads += 1;
    },
    topics: ["missions"],
    intervalMs: 60_000,
    liveIntervalMs: resolveSseIntervalMs(60_000, true, false),
  });
  const releaseLive = store.retain("features");
  await flush();

  // SSE disconnected (the store default): both backstops use intervalMs.
  assert.deepEqual(clock.delays().sort((a, b) => a - b), [60_000, 60_000]);
  assert.equal(coreLoads, 1, "each retain starts its immediate read");
  assert.equal(liveLoads, 1);

  // SSE becomes healthy: every active entry clears and fresh-kicks, then
  // re-arms with its liveIntervalMs.
  store.setSseConnected(true);
  await flush();
  assert.deepEqual(clock.delays().sort((a, b) => a - b), [60_000, 240_000]);
  assert.equal(coreLoads, 2, "the reconnect kicks one fresh Core Lines read");
  assert.equal(liveLoads, 2, "the reconnect kicks one fresh live-poll read");

  releaseCore();
  releaseLive();
  store.dispose();
});

test("advancing the manual clock fires the keepInterval backstop at 60s and the stretched one at 240s", async () => {
  const clock = new RecordingClock();
  const store = makeCadenceStore(clock);
  let coreCalls = 0;
  let attentionCalls = 0;

  store.register({
    key: "core-lines",
    load: async () => {
      coreCalls += 1;
    },
    topics: ["core_lines"],
    intervalMs: 60_000,
    liveIntervalMs: resolveSseIntervalMs(60_000, true, true),
  });
  store.register({
    key: "attention",
    load: async () => {
      attentionCalls += 1;
    },
    topics: ["attention"],
    intervalMs: 60_000,
    liveIntervalMs: resolveSseIntervalMs(60_000, true, false),
  });
  const releaseCore = store.retain("core-lines");
  const releaseAttention = store.retain("attention");
  await flush();
  store.setSseConnected(true);
  await flush();
  assert.deepEqual(clock.delays().sort((a, b) => a - b), [60_000, 240_000]);

  // Advance to the 60 s boundary: only Core Lines' keepInterval timer is due.
  clock.advance(60_000);
  await flush();
  assert.equal(coreCalls, 3, "Core Lines: retain + reconnect kick + 60s backstop");
  assert.equal(attentionCalls, 2, "the 240 s stretched backstop does not fire at 60 s");

  // Advance another 180 s (to 240 s): Core Lines' re-armed 120 s timer and
  // the attention 240 s timer both fire in due order.
  clock.advance(180_000);
  await flush();
  assert.equal(attentionCalls, 3, "the stretched backstop fires at the 240 s boundary");
  assert.equal(coreCalls, 4, "Core Lines' next 60 s backstop fired at 120 s");

  releaseCore();
  releaseAttention();
  store.dispose();
});

// ---------------------------------------------------------------------------
// Source contracts
// ---------------------------------------------------------------------------

test("Core Lines pins the 60s constant, the core_lines topic and the keepInterval opt-out via useStorePoll", () => {
  assert.match(
    coreLinesSource,
    /export const CORE_LINES_POLL_MS = 60_000;/,
    "Core Lines' own cadence is one minute",
  );
  const call =
    /useStorePoll\("core-lines",\s*fetchCoreLines,\s*CORE_LINES_POLL_MS,\s*\{([^}]*)\}\)/s.exec(
      coreLinesSource,
    );
  assert.ok(call, "CoreLinesLive calls useStorePoll with the core-lines key and CORE_LINES_POLL_MS");
  const options = call[1];
  assert.match(options, /live:\s*\["core_lines"\]/, "the drill/backup/host invalidation stays enabled");
  assert.match(options, /keepInterval:\s*true/, "the 60 s backstop must not stretch to four minutes");
  assert.match(
    coreLinesSource,
    /import \{ useStorePoll \} from "\.\.\/\.\.\/storePoll";/,
    "Core Lines imports the unified hook",
  );
  assert.doesNotMatch(
    coreLinesSource,
    /import \{[^}]*\busePoll\b[^}]*\} from "\.\.\/\.\.\/api";/,
    "the legacy api usePoll import is gone",
  );
});

test("storePoll wires resolveSseIntervalMs into the kernel registration and api.ts no longer ships the legacy predicate", () => {
  assert.match(storePollSource, /export function resolveSseIntervalMs\(/);
  assert.match(
    storePollSource,
    /return hasLiveTopics && !keepInterval \? intervalMs \* LIVE_STRETCH : intervalMs;/,
  );
  assert.match(storePollSource, /liveIntervalMs:\s*sseIntervalMs/, "the resolved delay reaches the spec");
  assert.match(storePollSource, /appStore\.register<T>\(\{/);
  assert.doesNotMatch(apiSource, /backstopTickSkipped/, "the legacy stretch predicate was deleted");
  assert.doesNotMatch(apiSource, /export function usePoll\b/, "the legacy usePoll hook was deleted");
  assert.doesNotMatch(apiSource, /export const LIVE_STRETCH/, "the constant moved to storePoll.ts");
});
