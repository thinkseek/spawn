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
  streamUrl, streamHeaders, ALL_TOPICS, EVENT_NAMES, recordDomain, eventDomain, recordType, topicsOf,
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

test("liveTopics standalone release contract has zero node_modules/react imports", () => {
  for (const rel of ["./liveTopics.test.ts", "../src/framework/store.ts", "../src/stream.ts"]) {
    const src = readFileSync(new URL(rel, import.meta.url), "utf8");
    assert.doesNotMatch(src, /\bfrom\s+["'](?!node:|\.)[^"']+["']/, `${rel} must not import bare packages`);
  }
});
