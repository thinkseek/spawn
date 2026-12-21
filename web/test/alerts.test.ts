// Alerts, approvals, notices, outbox, subscriptions, automations, and delayed-status contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as A from "../src/attention.ts";
import * as AP from "../src/approvals.ts";
import * as OB from "../src/outbox.ts";
import * as SUB from "../src/subscriptions.ts";
import * as AU from "../src/automations.ts";
import * as AA from "../src/attentionAlerts.ts";

test("attention normalization, marking, and holds", () => {
  const att = A.normalizeAttention({ pending: [], told: [] });
  assert.deepEqual(att.pending, []);
  const nh = A.needsHuman(att, []);
  assert.equal(nh.count, 0);
  const marked = A.markNeedsHuman([{ session_id: "s1", agent_id: "a1", attention: false }], nh);
  assert.equal(marked[0].attention, false);
  assert.equal(A.lastParagraph("a\n\nb"), "b");
  assert.deepEqual(A.normalizeHolds([]), []);
});

test("approvals body/url/verdict/label grammar", () => {
  assert.equal(AP.actUrl("sess-1"), "/api/approvals/sess-1/act");
  assert.equal(AP.textActBody(null, "hi", "k1"), null);
  assert.deepEqual(AP.textActBody("sess-1", "hi", "k1"), { action: "text", text: "hi", key: "k1" });
  assert.ok(AP.labelWords("approve", "en").length > 0);
  assert.ok(AP.kindText("permission", "en").length > 0);
  assert.ok(AP.actVerdict(409, {}) !== undefined);
  assert.equal(AP.probeWritable(200, { writable: true }).writable, true);
  assert.equal(AP.probeWritable(403, { error: "read only" }).writable, false);
});

test("outbox constants and queue key helpers", () => {
  assert.equal(OB.OUTBOX_DB, "spawn.outbox");
  assert.equal(OB.OUTBOX_STORE, "messages");
  assert.equal(OB.IDB_OPEN_TIMEOUT_MS, 3000);
});

test("subscriptions masking, normalization and formatting", () => {
  assert.equal(SUB.SUBSCRIPTIONS_URL, "/api/subscriptions");
  assert.equal(SUB.SUBSCRIPTION_TRAFFIC_URL, "/api/cost?window=24h");
  assert.equal(SUB.maskAccount("abcdef123456"), "ab***6");
  assert.equal(SUB.maskAccount(null), null);
  assert.throws(() => SUB.normalizeSubscriptions(null));
  const norm = SUB.normalizeSubscriptions({
    generated_at_ms: 1000,
    keep: { available: true, stale: false, leases: [] },
    accounts: [],
    presets: [],
    pools: [
      {
        id: "google:keep:agy-neon-1",
        provider: "google",
        kind: "agy_cli",
        source: "keep",
        available: true,
        availability: "available",
        active_nodes: ["n252"],
        authorized_nodes: ["n199", "n252"],
        nodes: ["n199", "n252"],
        accounts: ["agy-neon-1"],
        billing_kinds: ["oauth_subscription"],
        leases_in_use: 1,
        max_concurrency: 32,
        max_nodes: 16,
      },
    ],
    local_quotas: [
      {
        node: "n252",
        engine: "agy",
        profile: "t3-ac0a3dfd",
        family: "gemini",
        remaining_pct: 84,
        five_hour_pct: 91,
        weekly_pct: 84,
        disabled: false,
        available: true,
        reset_at_ms: 1798327001000,
        probed_at_ms: 1797868800000,
      },
    ],
  });
  assert.deepEqual(norm.pools[0]?.active_nodes, ["n252"]);
  assert.deepEqual(norm.pools[0]?.authorized_nodes, ["n199", "n252"]);
  assert.equal(norm.pools[0]?.max_concurrency, 32);
  assert.equal(norm.local_quotas.length, 1);
  assert.equal(norm.local_quotas[0]?.remaining_pct, 84);
  const traffic = SUB.normalizeSubscriptionTraffic({
    window: "24h",
    total: { usd: 1.25, tokens: { input: 1000, output: 500, cache_read: 2000, cache_write: 0 }, unpriced_tokens: 0 },
    models: [{ model: "gemini-pro", usd: 0.5, tokens: { input: 1000, output: 500, cache_read: 2000, cache_write: 0 }, unpriced_tokens: 0 }],
    sessions: { total: { usd: 0, tokens: { input: 300, output: 200, cache_read: 0, cache_write: 0 }, unpriced_tokens: 0 } },
  });
  assert.equal(traffic.total_tokens, 3500);
  assert.equal(traffic.sessions_tokens, 500);
  assert.equal(traffic.models[0]?.model, "gemini-pro");
  assert.equal(SUB.formatTokenVolume(1_500_000), "1.50M");
  assert.ok(SUB.availabilityText("available", null, "en").length > 0);
  assert.ok(SUB.poolsSummary([], "en").length >= 0);
  assert.equal(SUB.formatMicroUsd(1_000_000), "$1.00");
  assert.equal(SUB.formatMicroUsd(null), "—");
});

test("automations board, trigger and publish payloads", () => {
  const board = AU.normalizeAutomationsBoard({});
  assert.deepEqual(board.automations, []);
  assert.deepEqual(board.timeline, []);
  assert.equal(AU.formatUsdMicros(2_500_000), "$2.5000");
  assert.ok(
    AU.describeTrigger({ kind: "schedule", cron: "0 * * * *", timezone: "UTC", misfire: { kind: "skip" } } as never).includes("0 * * * *"),
  );
  assert.deepEqual(AU.approvePublishPayload(7), { op: "approve_publish", run_id: 7 });
  assert.equal(AU.isDraftAwaitingPublishDecision({ category: "draft_awaiting_publish", run_id: 7 } as never), true);
  assert.equal(AU.isDraftAwaitingPublishDecision({ category: "other", run_id: 7 } as never), false);
});

test("desktop attention tab title and window attendance", () => {
  assert.match(AA.formatTabTitle("Spawn", 3), /Spawn/);
  assert.equal(AA.isWindowAttended({ visibilityState: "visible", hasFocus: () => true } as never), true);
  assert.equal(AA.isWindowAttended({ visibilityState: "hidden", hasFocus: () => false } as never), false);
});
