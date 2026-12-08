// Issue #619 — the delayedStatus hysteresis primitive: a transient hint shows
// only after holding 400 ms, and once shown stays at least 400 ms.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  delayedStatusDeadline,
  shownDelayedStatus,
  stepDelayedStatus,
  type DelayedStatusState,
} from "../src/delayedStatus.ts";

/** A fake clock and a driver that steps the machine the way the hook does:
 * the timer for `delayedStatusDeadline` fires and re-steps with `deadlinePassed`. */
function driver(key = "k") {
  let t = 0;
  let state: DelayedStatusState<string> | null = null;
  let value: string | null = null;
  let currentKey = key;
  const now = () => t;
  const step = (deadlinePassed = false) => {
    state = stepDelayedStatus(state, { key: currentKey, value, deadlinePassed }, now);
    return state;
  };
  return {
    set(next: string | null, nextKey = currentKey) {
      value = next;
      currentKey = nextKey;
      return step();
    },
    /** Advance the clock, firing the pending timer if its deadline falls inside. */
    advance(ms: number) {
      const target = t + ms;
      for (;;) {
        const deadline = state === null ? null : delayedStatusDeadline(state);
        if (deadline === null || deadline > target) break;
        t = deadline;
        const before = state;
        step(true);
        if (state === before) break;
      }
      t = target;
    },
    shown: () => (state === null ? null : shownDelayedStatus(state, currentKey)),
    get state() {
      return state;
    },
  };
}

test("a status cleared within 400 ms never becomes visible", () => {
  const d = driver();
  d.set("checking");
  assert.equal(d.state?.phase, "pending");
  assert.equal(d.shown(), null);
  d.advance(150);
  assert.equal(d.shown(), null);
  d.set(null);
  assert.equal(d.state?.phase, "idle");
  d.advance(1_000);
  assert.equal(d.shown(), null, "the pending deadline died with the status");
});

test("a status held 400 ms shows, then stays 400 ms after it clears", () => {
  const d = driver();
  d.set("checking");
  d.advance(399);
  assert.equal(d.shown(), null);
  d.advance(1);
  assert.equal(d.shown(), "checking", "visible exactly at showAt");
  assert.equal(d.state?.phase === "shown" && d.state.holdUntil, 800);
  d.advance(10);
  d.set(null);
  assert.equal(d.shown(), "checking", "cleared early but still held");
  d.advance(389);
  assert.equal(d.shown(), "checking");
  d.advance(1);
  assert.equal(d.state?.phase, "idle");
  assert.equal(d.shown(), null);
});

test("a status cleared after the hold window leaves at once", () => {
  const d = driver();
  d.set("syncing");
  d.advance(400);
  d.advance(1_000);
  assert.equal(d.shown(), "syncing");
  assert.equal(d.state && delayedStatusDeadline(d.state), 800);
  d.set(null);
  assert.equal(d.state?.phase, "idle");
});

test("a status that returns during the hold keeps showing, with the newest value", () => {
  const d = driver();
  d.set("a");
  d.advance(400);
  d.set(null);
  d.advance(100);
  d.set("b");
  assert.equal(d.shown(), "b");
  d.advance(10_000);
  assert.equal(d.shown(), "b", "a live status never expires");
});

test("a key switch resets at once: no status crosses from one entity to the next", () => {
  const d = driver("session-1");
  d.set("checking");
  d.advance(400);
  assert.equal(d.shown(), "checking");
  d.set("checking", "session-2");
  assert.deepEqual(d.state, { phase: "pending", key: "session-2", showAt: 800 });
  assert.equal(d.shown(), null, "the old entity's hint is not carried over");
  d.set(null, "session-3");
  assert.deepEqual(d.state, { phase: "idle", key: "session-3" });
  // shownDelayedStatus is keyed too: a shown state never answers for another key.
  const shown: DelayedStatusState<string> = { phase: "shown", key: "a", value: "v", holdUntil: 9 };
  assert.equal(shownDelayedStatus(shown, "a"), "v");
  assert.equal(shownDelayedStatus(shown, "b"), null);
});

test("no transition returns the same state object", () => {
  const now = () => 100;
  const idle: DelayedStatusState<string> = { phase: "idle", key: "k" };
  assert.ok(Object.is(stepDelayedStatus(idle, { key: "k", value: null, deadlinePassed: false }, now), idle));
  const pending: DelayedStatusState<string> = { phase: "pending", key: "k", showAt: 500 };
  assert.ok(Object.is(stepDelayedStatus(pending, { key: "k", value: "x", deadlinePassed: false }, now), pending));
  const value = { text: "checking" };
  const shown: DelayedStatusState<typeof value> = { phase: "shown", key: "k", value, holdUntil: 500 };
  assert.ok(Object.is(stepDelayedStatus(shown, { key: "k", value, deadlinePassed: false }, now), shown));
  assert.ok(Object.is(stepDelayedStatus(shown, { key: "k", value: null, deadlinePassed: false }, now), shown), "held");
  const changed = stepDelayedStatus(shown, { key: "k", value: { text: "other" }, deadlinePassed: false }, now);
  assert.ok(!Object.is(changed, shown));
  assert.equal(changed.phase === "shown" && changed.holdUntil, 500, "a new value keeps the hold deadline");
});

test("deadlinePassed advances a timer that fired a hair early; custom delays apply", () => {
  const pending: DelayedStatusState<string> = { phase: "pending", key: "k", showAt: 1_000 };
  const early = () => 999;
  assert.ok(Object.is(stepDelayedStatus(pending, { key: "k", value: "x", deadlinePassed: false }, early), pending));
  assert.deepEqual(stepDelayedStatus(pending, { key: "k", value: "x", deadlinePassed: true, minVisibleMs: 50 }, early), {
    phase: "shown",
    key: "k",
    value: "x",
    holdUntil: 1_049,
  });
  assert.deepEqual(stepDelayedStatus(null, { key: "k", value: "x", deadlinePassed: false, showDelayMs: 10 }, () => 5), {
    phase: "pending",
    key: "k",
    showAt: 15,
  });
  assert.equal(delayedStatusDeadline({ phase: "idle", key: "k" }), null);
});

test("the hook clears its timer on change/unmount, and the live hints go through it", () => {
  const read = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
  const hook = read("delayedStatus.ts");
  assert.match(hook, /return \(\) => window\.clearTimeout\(timer\);\s*\}, \[nextDeadline\]\);/, "one timer per deadline, cleared");
  const action = read("components/home/ActionRequired.tsx");
  assert.match(action, /useDelayedStatus\("probe", probe\.state === "checking" \? probe : null\)/);
  assert.match(action, /if \(probe\.state === "checking" && checking === null\) return null;/);
  const discovery = read("components/agents/AgentDiscoverySidebar.tsx");
  assert.match(discovery, /useDelayedStatus\("terminals", terminalsRead\.kind === "reading" && rawAgents\.length === 0/);
  assert.match(discovery, /\{discovering !== null \? \(/);
});
