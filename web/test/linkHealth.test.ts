import assert from "node:assert/strict";
import { test } from "node:test";

import {
  DISCONNECT_GRACE_MS,
  SEVERE_RTT_MS,
  SLOW_ENTER_MS,
  SLOW_EXIT_MS,
  SLOW_RTT_MS,
  deriveLinkTone,
  dismissServerStall,
  getLinkHealth,
  linkStatusLabel,
  recordReadCancel,
  recordReadFailure,
  recordReadStart,
  recordReadSuccess,
  recordServerStall,
  resetLinkHealthForTests,
  sanitizeLinkError,
  serverStallNotice,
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
  const singleTransient = getLinkHealth();
  assert.equal(singleTransient.slowReads, 1);
  assert.equal(singleTransient.consecutiveSlowReads, 1);
  assert.equal(singleTransient.slowLatched, false);
  assert.equal(deriveLinkTone(singleTransient), "live");

  recordReadStart();
  recordReadSuccess(SLOW_RTT_MS + 300, 3_000);
  const slow = getLinkHealth();
  assert.equal(slow.slowReads, 2);
  assert.equal(slow.consecutiveSlowReads, 2);
  assert.equal(slow.slowLatched, true);
  assert.equal(deriveLinkTone(slow), "slow");
  assert.match(linkStatusLabel(slow, "zh"), /延迟较高 1800ms/);
  assert.match(linkStatusLabel(slow, "en"), /Slow 1800ms/);

  // Hysteresis deadband: 1300ms resets consecutiveSlowReads but stays latched
  // until both latest RTT and EWMA fall below SLOW_EXIT_MS (1200ms).
  recordReadStart();
  recordReadSuccess(SLOW_EXIT_MS + 100, 4_000);
  const deadband = getLinkHealth();
  assert.equal(deadband.consecutiveSlowReads, 0);
  assert.equal(deadband.slowLatched, true);
  assert.equal(deriveLinkTone(deadband), "slow");

  recordReadStart();
  recordReadSuccess(SLOW_EXIT_MS - 300, 5_000);
  const recovered = getLinkHealth();
  assert.equal(recovered.slowLatched, false);
  assert.equal(deriveLinkTone(recovered), "live");

  // Severe single spike >= SEVERE_RTT_MS enters slow immediately.
  recordReadStart();
  recordReadSuccess(SEVERE_RTT_MS, 6_000);
  const severe = getLinkHealth();
  assert.equal(severe.slowLatched, true);
  assert.equal(deriveLinkTone(severe), "slow");
  assert.ok(SLOW_ENTER_MS > SLOW_RTT_MS);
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

test("failures degrade from slow to offline after 3 consecutive misses and recover on success", (t) => {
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
  // Issue #622: the stream is up, so the server is reached: failed board
  // reads are those reads' failures, never "offline".
  assert.equal(deriveLinkTone(getLinkHealth()), "slow");
  assert.equal(getLinkHealth().lastError, "timeout");
  updateSseLinkState("probing");
  assert.equal(deriveLinkTone(getLinkHealth()), "slow");
  // The stream down as well, past the grace: now the link is offline.
  t.mock.timers.enable({ apis: ["setTimeout"] });
  updateSseLinkState("reconnecting", "EOF");
  t.mock.timers.tick(DISCONNECT_GRACE_MS);
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
  updateSseLinkState("connected");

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

test("a browser offline the live stream disproves leaves the link up (issue #622)", () => {
  resetLinkHealthForTests(true);
  updateSseLinkState("connected");
  setBrowserOnline(false);
  assert.equal(getLinkHealth().sseState, "connected", "the stream's state is the stream's");
  assert.notEqual(deriveLinkTone(getLinkHealth()), "offline");
  updateSseLinkState("reconnecting", "Failed to fetch");
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
  assert.equal(linkStatusLabel(getLinkHealth(), "en"), "Network offline");
});

test("sanitizeLinkError strips raw bodies, paths, and tokens into closed telemetry labels", () => {
  assert.equal(sanitizeLinkError(null), null);
  assert.equal(sanitizeLinkError("   "), null);
  assert.equal(sanitizeLinkError("HTTP 502: secret upstream token=abc /internal/path"), "HTTP 502");
  assert.equal(sanitizeLinkError("401 unauthorized bearer xyz"), "HTTP 401");
  assert.equal(sanitizeLinkError("403 forbidden origin"), "HTTP 403");
  assert.equal(sanitizeLinkError("Request timed out after 10000ms"), "timeout");
  assert.equal(sanitizeLinkError("TypeError: Failed to fetch https://secret.invalid"), "network");
  assert.equal(sanitizeLinkError("arbitrary server stack trace /etc/passwd"), "transport error");

  resetLinkHealthForTests(true);
  updateSseLinkState("reconnecting", "SSE failed with /internal/secret?token=abc");
  recordReadFailure("HTTP 503: pg password leaked");
  const h = getLinkHealth();
  assert.equal(h.sseError, "transport error");
  assert.equal(h.lastError, "HTTP 503");
});

test("a drop shorter than the grace never shows; a lasting one or an offline browser does", (t) => {
  t.mock.timers.enable({ apis: ["setTimeout"] });
  resetLinkHealthForTests(true);
  updateSseLinkState("connected");
  // A rolling restart: down and back within the grace, never shown.
  updateSseLinkState("reconnecting", "EOF");
  updateSseLinkState("connecting");
  t.mock.timers.tick(DISCONNECT_GRACE_MS - 1);
  assert.equal(deriveLinkTone(getLinkHealth()), "live");
  updateSseLinkState("connected");
  t.mock.timers.tick(DISCONNECT_GRACE_MS);
  assert.equal(getLinkHealth().sseState, "connected");
  // A drop that lasts shows once the grace (from its start) is out.
  updateSseLinkState("reconnecting", "EOF");
  t.mock.timers.tick(DISCONNECT_GRACE_MS - 1);
  updateSseLinkState("connecting", "EOF");
  t.mock.timers.tick(1);
  assert.equal(getLinkHealth().sseState, "connecting");
  assert.equal(deriveLinkTone(getLinkHealth()), "reconnecting");
  // The browser going offline shows a held drop at once.
  updateSseLinkState("connected");
  updateSseLinkState("reconnecting", "Failed to fetch");
  setBrowserOnline(false);
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
  // An explicit offline never waits.
  setBrowserOnline(true);
  updateSseLinkState("connected");
  updateSseLinkState("offline", "HTTP 401");
  assert.equal(deriveLinkTone(getLinkHealth()), "offline");
});

test("a server stall shows once per incident, in both languages", () => {
  resetLinkHealthForTests(true);
  const stall = { duration_ms: 4_200, detected_at_ms: 1_000, load_1m: 18, cpu_count: 8 };
  recordServerStall(stall);
  assert.deepEqual(getLinkHealth().serverStall, stall);
  dismissServerStall();
  // Every later `ready` repeats the incident: dismissed, it stays dismissed.
  recordServerStall({ ...stall });
  assert.equal(getLinkHealth().serverStall, null);
  recordServerStall({ ...stall, detected_at_ms: 2_000 });
  assert.equal(getLinkHealth().serverStall?.detected_at_ms, 2_000);

  assert.equal(serverStallNotice(stall, "zh"), "服务端刚才卡顿 4.2s（负载 18 / 8 核），现已恢复");
  assert.equal(serverStallNotice(stall, "en"), "Server stalled for 4.2s (load 18 / 8 cores) — recovered");
  const bare = { ...stall, load_1m: null };
  assert.equal(serverStallNotice(bare, "zh"), "服务端刚才卡顿 4.2s，现已恢复");
  assert.equal(serverStallNotice(bare, "en"), "Server stalled for 4.2s — recovered");
});
