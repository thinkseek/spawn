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
        five_hour_reset_at_ms: 1798327001000,
        weekly_reset_at_ms: 1798413401000,
        account_fp: "0123456789abcdef",
        account_label: "q1***",
        probed_at_ms: 1797868800000,
      },
    ],
    channels: [
      {
        id: "google:gemini:acct:0123456789abcdef",
        group: "frontier_core",
        billing_tier: "fixed_subscription",
        state: "active",
        provider: "google",
        family: "gemini",
        label: "Google Gemini · q1***",
        account_fp: "0123456789abcdef",
        shared_nodes: ["mac24", "n252"],
        counted_once: true,
        active_schedulable: true,
        weekly_pct: 84,
        five_hour_pct: 91,
        weekly_reset_at_ms: 1798413401000,
        five_hour_reset_at_ms: 1798327001000,
        last_probed_ms: 1797868800000,
      },
    ],
    quota_summary: {
      active_weekly_pct: 84,
      all_weekly_pct: 84,
      frontier_active_weekly_pct: 84,
      frontier_all_weekly_pct: 84,
      other_standby_weekly_pct: null,
      other_active_non_pct_count: 1,
      bottleneck: {
        id: "google:gemini:acct:0123456789abcdef",
        label: "Google Gemini · q1***",
        remaining_pct: 84,
        reset_at_ms: 1798413401000,
      },
      stale_sources: [],
    },
  });
  assert.deepEqual(norm.pools[0]?.active_nodes, ["n252"]);
  assert.deepEqual(norm.pools[0]?.authorized_nodes, ["n199", "n252"]);
  assert.equal(norm.pools[0]?.max_concurrency, 32);
  assert.equal(norm.local_quotas.length, 1);
  assert.equal(norm.local_quotas[0]?.remaining_pct, 84);
  assert.equal(norm.local_quotas[0]?.weekly_reset_at_ms, 1798413401000);
  assert.equal(norm.channels.length, 1);
  assert.deepEqual(norm.channels[0]?.shared_nodes, ["mac24", "n252"]);
  assert.equal(norm.quota_summary?.active_weekly_pct, 84);
  assert.equal(norm.quota_summary?.bottleneck?.remaining_pct, 84);
  assert.equal(norm.counts.channels, 1);
  assert.equal(SUB.formatQuotaPct(43.67), "43.7%");
  assert.equal(SUB.formatQuotaPct(null), "—");
  assert.equal(SUB.billingTierLabel("payg_api", "en"), "PAYG API");
  assert.equal(SUB.channelStateLabel("standby_disabled", "zh"), "备用停派");
  const traffic = SUB.normalizeSubscriptionTraffic({
    window: "24h",
    total: { usd: 1.25, tokens: { input: 1000, output: 500, cache_read: 2000, cache_write: 0 }, unpriced_tokens: 0 },
    models: [{ model: "gemini-pro", usd: 0.5, tokens: { input: 1000, output: 500, cache_read: 2000, cache_write: 0 }, unpriced_tokens: 0 }],
    node_usage: { total: { usd: 0.4, tokens: { input: 600, output: 100, cache_read: 300, cache_write: 0 }, unpriced_tokens: 0 } },
  });
  assert.equal(traffic.total_tokens, 3500);
  assert.equal(traffic.node_usage_tokens, 1000);
  assert.equal(traffic.models[0]?.model, "gemini-pro");
  assert.equal(SUB.formatTokenVolume(1_500_000), "1.50M");
  assert.ok(SUB.availabilityText("available", null, "en").length > 0);
  assert.ok(SUB.poolsSummary([], "en").length >= 0);
  assert.equal(SUB.formatMicroUsd(1_000_000), "$1.00");
  assert.equal(SUB.formatMicroUsd(null), "—");
});

test("subscriptions soonest-reset sorting and <24h expiring-soon highlight", () => {
  const now = 1_800_000_000_000;
  const H = 3_600_000;
  const mkQuota = (profile: string, remaining_pct: number | null, reset_at_ms: number | null, disabled = false): SUB.LocalQuota => ({
    node: "n252", engine: "agy", profile, family: "gemini",
    remaining_pct, five_hour_pct: null, weekly_pct: null, disabled, available: !disabled,
    reset_at_ms, five_hour_reset_at_ms: null, weekly_reset_at_ms: null,
    account_fp: null, account_label: null, probed_at_ms: now - 1000,
  });
  const sorted = SUB.sortLocalQuotasByReset(
    [
      mkQuota("null-reset", 90, null),
      mkQuota("past-reset", 90, now - H),
      mkQuota("later-48h", 80, now + 48 * H),
      mkQuota("soon-5h", 98, now + 5 * H),
      mkQuota("low-3h", 10, now + 3 * H),
    ],
    now,
  );
  assert.deepEqual(sorted.map((q) => q.profile), ["low-3h", "soon-5h", "later-48h", "null-reset", "past-reset"]);
  assert.equal(SUB.isLocalQuotaExpiringSoon(mkQuota("soon-5h", 98, now + 5 * H), now), true);
  assert.equal(SUB.isLocalQuotaExpiringSoon(mkQuota("low-3h", 19, now + 3 * H), now), false);
  assert.equal(SUB.isLocalQuotaExpiringSoon(mkQuota("later-48h", 98, now + 48 * H), now), false);
  assert.equal(SUB.isLocalQuotaExpiringSoon(mkQuota("disabled-5h", 98, now + 5 * H, true), now), false);
  assert.equal(SUB.isLocalQuotaExpiringSoon(mkQuota("past-5h", 98, now - H), now), false);

  const mkCh = (id: string, weekly_pct: number | null, weekly_reset_at_ms: number | null, state: SUB.ChannelState = "active"): SUB.UnifiedChannel => ({
    id, group: "frontier_core", billing_tier: "fixed_subscription", state, provider: "google", family: "gemini",
    label: id, account_fp: null, shared_nodes: ["n252"], counted_once: true, active_schedulable: state === "active",
    weekly_pct, five_hour_pct: null, weekly_reset_at_ms, five_hour_reset_at_ms: null, last_probed_ms: now - 1000, note: null,
  });
  const sortedCh = SUB.sortChannelsByReset([mkCh("none", 90, null), mkCh("d2", 90, now + 48 * H), mkCh("h6", 95, now + 6 * H)], now);
  assert.deepEqual(sortedCh.map((c) => c.id), ["h6", "d2", "none"]);
  assert.equal(SUB.isChannelExpiringSoon(mkCh("h6", 95, now + 6 * H), now), true);
  assert.equal(SUB.isChannelExpiringSoon(mkCh("standby", 95, now + 6 * H, "standby_disabled"), now), false);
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

test("automations board normalizer drops or defaults malformed items without throwing", () => {
  const board = AU.normalizeAutomationsBoard({
    automations: [
      { id: 1, name: "scheduled", state: { kind: "active" }, paid_auth: { kind: "subscription_only" }, outbound_auth: { kind: "draft_only" }, trigger_spec: { kind: "schedule", cron: "0 * * * *", timezone: "UTC", misfire: { kind: "skip" } } },
      { id: 2, name: "bad-trigger", state: { kind: "active" }, trigger_spec: { kind: "nope" } },
      { name: "missing-id", state: { kind: "active" }, trigger_spec: { kind: "event", source: "s", event_type: "e" } },
      null,
      { id: 3, name: "defaulted", state: { kind: "bogus" }, paid_auth: { kind: "bogus" }, outbound_auth: { kind: "bogus" }, delivery_target: { kind: "bogus" }, trigger_spec: { kind: "event", source: "s", event_type: "e" } },
    ],
    timeline: [
      { run_id: 10, outbound_state: { kind: "nope" }, status: "weird" },
      { outbound_state: { kind: "not_required" } },
      { run_id: 11, outbound_state: null },
      "junk",
    ],
    summary: {
      deliverables: [{ run_id: 10, deliverable_ref: "d", outbound_state: { kind: "published_oops" } }, { deliverable_ref: "no-run" }, 7],
      decisions_needed: [
        { automation_id: 1, run_id: 10, category: "draft_awaiting_publish", summary: "ok" },
        { run_id: 10, category: "missing-automation" },
        { automation_id: 1, run_id: "bad", category: "x", summary: "y" },
      ],
    },
  });
  assert.deepEqual(board.automations.map((a) => a.id), [1, 3]);
  assert.deepEqual(board.automations[1].state, { kind: "stopped", stop_reason: { kind: "unknown" } });
  assert.deepEqual(board.automations[1].paid_auth, { kind: "subscription_only" });
  assert.deepEqual(board.automations[1].outbound_auth, { kind: "draft_only" });
  assert.deepEqual(board.automations[1].delivery_target, { kind: "mission_report", location: "" });
  for (const item of board.automations) assert.equal(typeof AU.describeTrigger(item.trigger_spec), "string");
  assert.deepEqual(board.timeline.map((r) => r.run_id), [10, 11]);
  assert.equal(board.timeline[0].status, "blocked");
  assert.deepEqual(board.timeline[0].outbound_state, { kind: "not_required" });
  assert.deepEqual(board.timeline[1].outbound_state, { kind: "not_required" });
  assert.deepEqual(board.summary.deliverables.map((d) => d.run_id), [10]);
  assert.deepEqual(board.summary.deliverables[0].outbound_state, { kind: "not_required" });
  assert.deepEqual(board.summary.decisions_needed.map((d) => [d.automation_id, d.run_id]), [[1, 10], [1, null]]);
});

test("automations board normalizer preserves sending outbound state", () => {
  const sending = { kind: "sending", idempotency_key: "k", channel: "c", recipient: "r", draft_ref: "d", attempted_at_ms: 7, verify_attempts: 2 };
  const board = AU.normalizeAutomationsBoard({ timeline: [{ run_id: 12, outbound_state: sending }], summary: {} });
  assert.equal(board.timeline.length, 1);
  assert.deepEqual(board.timeline[0].outbound_state, sending);
});
