// ADR-003 Finding 6: Core Lines keeps its 60-second backstop poll even
// with the `core_lines` live topic enabled. The generic usePoll stretch
// turns a live-topic poll's timer backstop into interval * LIVE_STRETCH
// (4 minutes at 60 s) while the stream is healthy; Core Lines' server folds
// performance/cost/intervention figures on its own minute, so its poll
// opts out with `keepInterval`.
//
// The stretch decision is the pure `backstopTickSkipped` predicate in
// src/api.ts (behavioral truth table), and the CoreLines call site is pinned
// by a source contract so the opt-out cannot be dropped silently.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { LIVE_STRETCH, backstopTickSkipped } from "../src/api.ts";

const coreLinesSource = readFileSync(
  new URL("../src/components/scorecard/CoreLines.tsx", import.meta.url),
  "utf8",
);
const apiSource = readFileSync(new URL("../src/api.ts", import.meta.url), "utf8");

const base = {
  force: false,
  hasLiveTopics: true,
  keepInterval: false,
  state: "live" as const,
  elapsedMs: 30_000,
  intervalMs: 60_000,
};

test("the stretch rule skips the backstop inside LIVE_STRETCH intervals only", () => {
  assert.equal(LIVE_STRETCH, 4);
  // 60 s poll, stream live, 30 s since the last read: the 60 s tick is
  // inside the 240 s stretched window and is skipped.
  assert.equal(backstopTickSkipped({ ...base }), true);
  // Exactly at the stretched boundary the tick runs (strict `<`).
  assert.equal(
    backstopTickSkipped({ ...base, elapsedMs: 60_000 * LIVE_STRETCH }),
    false,
  );
  assert.equal(
    backstopTickSkipped({ ...base, elapsedMs: 60_000 * LIVE_STRETCH + 1 }),
    false,
  );
  // A tick that is itself forced (a live signal's read, visibility return)
  // never goes through the stretch gate.
  assert.equal(backstopTickSkipped({ ...base, force: true }), false);
  // A poll without live topics keeps its plain interval.
  assert.equal(backstopTickSkipped({ ...base, hasLiveTopics: false }), false);
  // The stream is not healthy: the timer is the backstop and must run.
  for (const state of ["idle", "paused", "connecting", "retrying", "unauthorized"] as const) {
    assert.equal(backstopTickSkipped({ ...base, state }), false, state);
  }
});

test("keepInterval opts a poll out of the stretch at every elapsed time", () => {
  for (const elapsedMs of [0, 1, 30_000, 59_999, 60_000, 120_000, 239_999, 240_000]) {
    assert.equal(
      backstopTickSkipped({ ...base, keepInterval: true, elapsedMs }),
      false,
      `elapsed=${elapsedMs}`,
    );
  }
});

test("Core Lines pins a 60 s interval, the core_lines topic and the keepInterval opt-out", () => {
  assert.match(
    coreLinesSource,
    /export const CORE_LINES_POLL_MS = 60_000;/,
    "Core Lines' own cadence is one minute",
  );
  // The exact usePoll call: key, loader, interval constant, options.
  const call = /usePoll\("core-lines",\s*fetchCoreLines,\s*CORE_LINES_POLL_MS,\s*\{([^}]*)\}\)/s.exec(
    coreLinesSource,
  );
  assert.ok(call, "CoreLinesLive calls usePoll with the core-lines key and CORE_LINES_POLL_MS");
  const options = call[1];
  assert.match(options, /live:\s*\["core_lines"\]/, "the drill/backup/host invalidation stays enabled");
  assert.match(options, /keepInterval:\s*true/, "the 60 s backstop must not stretch to four minutes");
});

test("api.ts wires the opt-out through the predicate and the PollOptions type", () => {
  assert.match(apiSource, /keepInterval\?:\s*boolean/, "PollOptions declares keepInterval");
  assert.match(
    apiSource,
    /backstopTickSkipped\(\{[\s\S]*?keepInterval,[\s\S]*?\}\)/,
    "usePoll's tick delegates the stretch decision to backstopTickSkipped with keepInterval",
  );
  assert.match(
    apiSource,
    /\[key, intervalMs, checked, keepInterval, liveTopics\]/,
    "the effect re-subscribes when the opt-out changes",
  );
});
