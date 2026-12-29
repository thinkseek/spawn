// S2C folded live-topics/stream/poll contract. This filename is also run
// standalone by scripts/release-spawn.sh, so it stays self-contained.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  LIVE_STRETCH, CHECKED_AT_INTERVAL_MS, pollStoreKey, nextCheckedAt, resolveSseIntervalMs, nextFreshness,
} from "../src/framework/store.ts";
import {
  STREAM_URL, BACKOFF_MIN_MS, BACKOFF_MAX_MS, STALE_MS, transportHealth, transportUp, backoffMs,
  streamUrl, streamHeaders, ALL_TOPICS, BOARD_READS, EVENT_NAMES, recordDomain, eventDomain, recordType, topicsOf,
  LiveStream,
} from "../src/stream.ts";

test("poll cadence stretches live intervals and clamps checked-at", () => {
  assert.equal(LIVE_STRETCH, 4);
  assert.equal(CHECKED_AT_INTERVAL_MS, 30_000);
  assert.equal(resolveSseIntervalMs(2000, true, false), 8000);
  assert.equal(resolveSseIntervalMs(2000, false, false), 2000);
  assert.equal(resolveSseIntervalMs(2000, true, true), 2000, "keepInterval opts out of stretch");
  assert.match(pollStoreKey("/api/x"), /\/api\/x/);
  const fresh = nextFreshness(null, { hasData: true, dataChanged: true, error: null, updatedAt: 1000 });
  assert.deepEqual(fresh, { kind: "live_fresh", confirmedAtMs: 1000 });
  const errored = nextFreshness(fresh, { hasData: true, dataChanged: false, error: "timeout", updatedAt: 2000 });
  assert.deepEqual(errored, { kind: "subscription_failed", reason: "timeout", lastConfirmedAtMs: 2000 });
});

test("nextCheckedAt advances only on a new confirmed timestamp", () => {
  const base = { checked: true, updatedAt: 1000, lastUpdatedAt: null, dataChanged: false, lastCheckedAt: null };
  assert.equal(nextCheckedAt({ ...base }), 1000, "first emission");
  assert.equal(nextCheckedAt({ ...base, lastCheckedAt: 1000, dataChanged: true }), 1000);
  // Same confirmation (304) retains the previous checkedAt.
  assert.equal(nextCheckedAt({ checked: true, updatedAt: 1000, lastUpdatedAt: 1000, dataChanged: false, lastCheckedAt: 5000 }), 5000);
  // Data change advances immediately.
  assert.equal(nextCheckedAt({ checked: true, updatedAt: 9000, lastUpdatedAt: 1000, dataChanged: true, lastCheckedAt: 1000 }), 9000);
  // Without data change, wait for the 30s throttle.
  assert.equal(nextCheckedAt({ checked: true, updatedAt: 20000, lastUpdatedAt: 1000, dataChanged: false, lastCheckedAt: 1000 }), 1000);
  assert.equal(nextCheckedAt({ checked: true, updatedAt: 40000, lastUpdatedAt: 1000, dataChanged: false, lastCheckedAt: 1000 }), 40000);
  assert.equal(nextCheckedAt({ checked: false, updatedAt: 9, lastUpdatedAt: null, dataChanged: true, lastCheckedAt: null }), null);
  assert.equal(nextCheckedAt({ checked: true, updatedAt: null, lastUpdatedAt: null, dataChanged: true, lastCheckedAt: 3 }), 3);
});

test("stream constants and URL/header grammar", () => {
  assert.equal(STREAM_URL, "/api/stream");
  assert.equal(BACKOFF_MIN_MS, 1000);
  assert.equal(BACKOFF_MAX_MS, 30_000);
  assert.ok(STALE_MS > 0);
  assert.equal(streamUrl("http://h/api/stream", null), "http://h/api/stream");
  assert.equal(streamUrl("http://h/api/stream", 42), "http://h/api/stream?after=42");
  assert.equal(streamUrl("http://h/api/stream?x=1", 7), "http://h/api/stream?x=1&after=7");
  const hdr = streamHeaders({ Authorization: "Bearer t" }, 9);
  assert.equal(hdr.Accept, "text/event-stream");
  assert.equal(hdr["Cache-Control"], "no-cache");
  assert.equal(hdr["Last-Event-ID"], "9");
  assert.equal(hdr.Authorization, "Bearer t");
  assert.equal(streamHeaders({}, null)["Last-Event-ID"], undefined);
});

test("backoff is bounded exponential with injectable jitter", () => {
  assert.equal(backoffMs(0, 0), BACKOFF_MIN_MS / 2);
  assert.ok(backoffMs(0, 1) >= BACKOFF_MIN_MS);
  assert.ok(backoffMs(6, 0) <= BACKOFF_MAX_MS);
  assert.equal(backoffMs(30, 1), BACKOFF_MAX_MS);
});

test("transport health closed ADT", () => {
  assert.deepEqual(transportHealth({ state: "live" } as never), { kind: "connected" });
  assert.equal(transportUp(transportHealth({ state: "live" } as never)), true);
  assert.equal(transportUp(transportHealth({ state: "probing" } as never)), true);
  assert.equal(transportUp(transportHealth({ state: "retrying", attempt: 2, retry_at_ms: 1, error: "x" } as never)), false);
  assert.deepEqual(transportHealth({ state: "unauthorized" } as never), { kind: "auth_blocked" });
  for (const s of ["idle", "paused", "connecting"]) assert.equal(transportHealth({ state: s } as never).kind, "connecting");
});

test("topic/domain classification and event vocabulary", () => {
  assert.ok(ALL_TOPICS.length >= 5);
  assert.ok(EVENT_NAMES.length >= 1);
  assert.equal(recordDomain(null), null);
  assert.equal(recordDomain("totally.unknown"), null);
  assert.equal(recordType({ type: "x" }), null);
  assert.equal(recordType({ detail: { record: { type: "mission.update" } } }), "mission.update");
  assert.equal(eventDomain("session.compacted", {}), "session");
  assert.equal(eventDomain("session.linked", {}), "session");
  assert.equal(eventDomain("unknown.event", {}), null);
  const sig = { kind: "status" } as never;
  assert.deepEqual(topicsOf(sig), []);
  assert.ok(topicsOf({ kind: "resync" } as never).length >= ALL_TOPICS.length);
});

test("high-frequency engine_output events do not invalidate dashboard-wide topics while state transitions do", () => {
  const highFreqEvents = [
    "tool.started",
    "tool.completed",
    "tool.failed",
    "model.usage",
    "turn.stopped",
    "job.started",
    "job.ended",
  ] as const;
  const dashboardTopics = ["overview", "fleet", "attention", "approvals", "missions"] as const;

  for (const topic of dashboardTopics) {
    assert.equal(
      BOARD_READS[topic].includes("engine_output"),
      false,
      `${topic} must not subscribe to high-frequency engine_output`,
    );
  }
  for (const name of highFreqEvents) {
    assert.equal(eventDomain(name, {}), "engine_output", `${name} stays classified as engine_output`);
    assert.deepEqual(topicsOf({ kind: "event", id: 1, name, data: {} }), []);
  }

  // Burst proof: 100 high-frequency engine_output events produce 0 dashboard topic invalidations.
  let burstInvalidations = 0;
  for (let i = 0; i < 100; i += 1) {
    const name = highFreqEvents[i % highFreqEvents.length];
    burstInvalidations += topicsOf({ kind: "event", id: i + 1, name, data: {} }).length;
  }
  assert.equal(burstInvalidations, 0);

  // Genuine state-transition events still invalidate the dashboard-wide topics.
  assert.deepEqual(topicsOf({ kind: "event", id: 101, name: "execution.started", data: {} }), [
    "fleet", "overview", "attention", "approvals",
  ]);
  assert.deepEqual(topicsOf({ kind: "event", id: 102, name: "execution.ended", data: {} }), [
    "fleet", "overview", "attention", "approvals",
  ]);
  assert.equal(eventDomain("turn.failed", {}), "session");
  assert.deepEqual(topicsOf({ kind: "event", id: 103, name: "turn.failed", data: {} }), [
    "fleet", "overview", "attention", "approvals",
  ]);
  assert.deepEqual(
    topicsOf({
      kind: "event",
      id: 104,
      name: "control.recorded",
      data: { detail: { record: { type: "task.landed" } } },
    }),
    ["fleet", "overview", "attention", "missions", "approvals"],
  );
  assert.deepEqual(topicsOf({ kind: "event", id: 105, name: "command.finished", data: {} }), [
    "fleet", "overview", "attention", "approvals",
  ]);
  assert.deepEqual(topicsOf({ kind: "event", id: 106, name: "grading.recorded", data: {} }), [
    "missions", "approvals",
  ]);
  assert.deepEqual(topicsOf({ kind: "event", id: 107, name: "unknown.future_event", data: {} }), ALL_TOPICS);
});

test("liveTopics standalone release contract has zero node_modules/react imports", () => {
  for (const rel of ["./liveTopics.test.ts", "../src/framework/store.ts", "../src/stream.ts"]) {
    const src = readFileSync(new URL(rel, import.meta.url), "utf8");
    assert.doesNotMatch(src, /\bfrom\s+["'](?!node:|\.)[^"']+["']/, `${rel} must not import bare packages`);
  }
});

test("LiveStream clears its cursor on stop and reconnects fresh with the new auth epoch", async () => {
  let epoch = 0, token = "tok-a";
  const calls: Array<{ url: string; auth?: string }> = [], statuses: string[] = [];
  let releaseFirst: ((r: Response) => void) | null = null;
  const stream = new LiveStream({
    authEpoch: () => epoch, headers: () => ({ Authorization: `Bearer ${token}` }), setTimer: () => 0, clearTimer: () => {}, document: null, online: null,
    fetch: (url: string, init: { headers: Record<string, string> }) => {
      calls.push({ url, auth: init.headers.Authorization });
      if (calls.length === 1) return new Promise<Response>((resolve) => { releaseFirst = resolve; });
      const frame = new TextEncoder().encode('id: 7\nevent: ready\ndata: {"latest_event_id":7}\n\n');
      let sent = false, pending: Promise<{ done: boolean }> | null = null;
      return Promise.resolve({ ok: true, status: 200, body: { getReader: () => ({
        read: async () => { if (!sent) { sent = true; return { done: false, value: frame }; } return (pending ??= new Promise(() => {})); },
        cancel: async () => {},
      }) } });
    },
  } as never);
  stream.subscribe((s: { kind: string; status?: { state: string } }) => { if (s.kind === "status" && s.status) statuses.push(s.status.state); });
  const tick = () => new Promise((r) => setTimeout(r, 0));
  stream.start(); await tick();
  assert.equal(calls.length, 1); assert.ok(releaseFirst);
  epoch = 1; token = "tok-b"; stream.restart();
  releaseFirst!(new Response("nope", { status: 401 }));
  await tick(); await tick();
  assert.equal(calls.length, 2);
  assert.deepEqual([calls[1]?.url, calls[1]?.auth, statuses.includes("unauthorized"), stream.lastEventId], ["/api/stream", "Bearer tok-b", false, 7]);
  stream.stop();
  assert.deepEqual([stream.lastEventId, stream.status.last_event_id], [null, null]);
});


test("LiveStream ignores stale chunks after stop and resumes fresh from stopped", async () => {
  const epoch = 0, events: number[] = [], urls: string[] = [];
  let resolveRead: ((r: { done: boolean; value?: Uint8Array }) => void) | null = null;
  const stream = new LiveStream({
    authEpoch: () => epoch, headers: () => ({}), setTimer: () => 0, clearTimer: () => {}, document: null, online: null,
    fetch: (url: string) => {
      urls.push(url);
      let first = urls.length === 1;
      return Promise.resolve({ ok: true, status: 200, body: { getReader: () => ({
        read: () => {
          if (first) { first = false; return new Promise<{ done: boolean; value?: Uint8Array }>((resolve) => { resolveRead = resolve; }); }
          return new Promise<{ done: boolean }>(() => {});
        },
        cancel: async () => {},
      }) } });
    },
  } as never);
  stream.subscribe((s: { kind: string; id?: number }) => { if (s.kind === "event" && typeof s.id === "number") events.push(s.id); });
  const tick = () => new Promise((r) => setTimeout(r, 0));
  stream.start(); await tick();
  assert.equal(urls.length, 1); assert.ok(resolveRead);
  stream.stop();
  resolveRead!({ done: false, value: new TextEncoder().encode('id: 9\nevent: task.assigned\ndata: {"type":"mission.added"}\n\n') });
  await tick();
  assert.deepEqual([events, stream.lastEventId, stream.status.last_event_id], [[], null, null]);
  stream.start(); await tick();
  assert.deepEqual([urls[1], stream.lastEventId, stream.status.last_event_id], ["/api/stream", null, null]);
  stream.stop();
});

test("LiveStream stops processing frames when auth epoch changes mid-chunk and cancels the reader", async () => {
  let epoch = 0, cancels = 0;
  const events: number[] = [], urls: string[] = [];
  const stream = new LiveStream({
    authEpoch: () => epoch, headers: () => ({}), setTimer: () => 0, clearTimer: () => {}, document: null, online: null,
    fetch: (url: string) => {
      urls.push(url);
      if (urls.length > 1) return Promise.resolve({ ok: true, status: 200, body: { getReader: () => ({ read: () => new Promise<{ done: boolean }>(() => {}), cancel: async () => {} }) } });
      const chunk = new TextEncoder().encode('id: 1\nevent: task.assigned\ndata: {"type":"mission.added"}\n\nid: 2\nevent: task.assigned\ndata: {"type":"mission.added"}\n\n');
      let sent = false;
      return Promise.resolve({ ok: true, status: 200, body: { getReader: () => ({
        read: async () => { if (!sent) { sent = true; return { done: false, value: chunk }; } return new Promise<{ done: boolean }>(() => {}); },
        cancel: async () => { cancels += 1; },
      }) } });
    },
  } as never);
  stream.subscribe((s: { kind: string; id?: number }) => {
    if (s.kind === "event" && typeof s.id === "number") { events.push(s.id); epoch = 1; }
  });
  const tick = () => new Promise((r) => setTimeout(r, 0));
  stream.start(); await tick(); await tick();
  assert.deepEqual(events, [1]);
  assert.equal(stream.lastEventId, null);
  assert.equal(urls.length, 2);
  assert.equal(urls[1], "/api/stream");
  assert.ok(cancels >= 1, "auth-epoch advance must cancel the old reader");
  stream.stop();
});
