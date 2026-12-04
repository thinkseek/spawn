import assert from "node:assert/strict";
import { test } from "node:test";

import {
  SLOW_RTT_MS,
  deriveLinkTone,
  getLinkHealth,
  linkStatusLabel,
  recordReadCancel,
  recordReadFailure,
  recordReadStart,
  recordReadSuccess,
  resetLinkHealthForTests,
  setBrowserOnline,
  subscribeLinkHealth,
  updateSseLinkState,
} from "../src/linkHealth.ts";

test("linkHealth tracks SSE state, RTT latency, EWMA, and slow threshold", () => {
  resetLinkHealthForTests(true);

  const initial = getLinkHealth();
  assert.equal(initial.sseState, "connecting");
  assert.equal(initial.inFlight, 0);
  assert.equal(deriveLinkTone(initial), "reconnecting");
  assert.equal(linkStatusLabel(initial, "zh"), "连接中");
  assert.equal(linkStatusLabel(initial, "en"), "Connecting");

  updateSseLinkState("connected");
  assert.equal(deriveLinkTone(getLinkHealth()), "live");

  recordReadStart();
  assert.equal(getLinkHealth().inFlight, 1);
  recordReadSuccess(120, 1_000);
  const fast = getLinkHealth();
  assert.equal(fast.inFlight, 0);
  assert.equal(fast.lastRttMs, 120);
  assert.equal(fast.avgRttMs, 120);
  assert.equal(deriveLinkTone(fast), "live");
  assert.equal(linkStatusLabel(fast, "zh"), "在线 120ms");
  assert.equal(linkStatusLabel(fast, "en"), "Live 120ms");

  recordReadStart();
  recordReadSuccess(SLOW_RTT_MS + 300, 2_000);
  const slow = getLinkHealth();
  assert.equal(slow.slowReads, 1);
  assert.equal(deriveLinkTone(slow), "slow");
  assert.match(linkStatusLabel(slow, "zh"), /延迟较高 1800ms/);
  assert.match(linkStatusLabel(slow, "en"), /Slow 1800ms/);
});

test("recordReadCancel balances inFlight without polluting failure count", () => {
  resetLinkHealthForTests(true);
  updateSseLinkState("connected");

  recordReadStart();
  recordReadStart();
  assert.equal(getLinkHealth().inFlight, 2);

  recordReadCancel();
  assert.equal(getLinkHealth().inFlight, 1);
  assert.equal(getLinkHealth().consecutiveFailures, 0);
  assert.equal(getLinkHealth().lastError, null);

  recordReadCancel();
  recordReadCancel(); // Never goes negative
  assert.equal(getLinkHealth().inFlight, 0);
});

test("failures degrade from slow to offline after 3 consecutive misses and recover on success", () => {
  resetLinkHealthForTests(true);
  updateSseLinkState("connected");

  recordReadStart();
  recordReadFailure("HTTP 502", 1_000);
  assert.equal(getLinkHealth().consecutiveFailures, 1);
  assert.equal(deriveLinkTone(getLinkHealth()), "slow");

  recordReadStart();
  recordReadFailure("HTTP 503", 2_000);
  assert.equal(getLinkHealth().consecutiveFailures, 2);
  assert.equal(deriveLinkTone(getLinkHealth()), "slow");

  recordReadStart();
  recordReadFailure("timeout", 3_000);
  assert.equal(getLinkHealth().consecutiveFailures, 3);
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
  assert.equal(getLinkHealth().lastError, "timeout");

  recordReadStart();
  recordReadSuccess(85, 4_000);
  assert.equal(getLinkHealth().consecutiveFailures, 0);
  assert.equal(getLinkHealth().lastError, null);
  assert.equal(deriveLinkTone(getLinkHealth()), "live");
});

test("browser online/offline and subscribers update cleanly", () => {
  resetLinkHealthForTests(true);
  let notifications = 0;
  const unsub = subscribeLinkHealth(() => {
    notifications += 1;
  });

  setBrowserOnline(false);
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
  assert.equal(linkStatusLabel(getLinkHealth(), "zh"), "网络离线");
  assert.equal(linkStatusLabel(getLinkHealth(), "en"), "Network offline");
  assert.equal(notifications, 1);

  // Redundant no-op does not spam listeners
  setBrowserOnline(false);
  assert.equal(notifications, 1);

  setBrowserOnline(true);
  updateSseLinkState("reconnecting", "EOF");
  assert.equal(deriveLinkTone(getLinkHealth()), "reconnecting");
  assert.equal(notifications, 3);

  unsub();
  updateSseLinkState("connected");
  assert.equal(notifications, 3);
});
