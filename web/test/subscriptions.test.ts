import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { isSnapshotAllowed } from "../src/snapshotCache.ts";
import {
  SUBSCRIPTIONS_URL,
  availabilityText,
  availabilityTone,
  formatMicroUsd,
  maskAccount,
  normalizeSubscriptions,
  poolsSummary,
} from "../src/subscriptions.ts";

const now = 1_797_126_862_941;

function payload(overrides: Record<string, unknown> = {}) {
  return {
    generated_at_ms: now,
    read_only: true,
    keep: {
      available: true,
      reason: null,
      node: "n252",
      mode: "connected",
      last_contact_ms: now,
      clock_skew_ms: 0,
      stale: false,
      leases: [
        {
          lease_id: "kl_1",
          entry_id: "claude-main",
          provider: "anthropic",
          node: "n252",
          session: "session_worker_1",
          route: "claude",
          issued_at_ms: now - 60_000,
          expires_at_ms: now + 600_000,
        },
      ],
    },
    accounts: [
      {
        account_id: "alice@example.com",
        provider: "anthropic",
        billing_kind: "subscription",
        status: "active",
        status_reason: null,
        pool_id: "anthropic:keep:claude-main",
        budget_micro_usd: 50_000_000,
        budget_verified: true,
        spent_micro_usd: 1_250_000,
        committed_micro_usd: 0,
        in_flight_reserved_micro_usd: 500_000,
        available_micro_usd: 48_250_000,
        updated_at_ms: now,
      },
    ],
    pools: [
      {
        id: "anthropic:keep:claude-main",
        provider: "anthropic",
        source: "keep+budget",
        available: true,
        availability: "available",
        unavailable_reason: null,
        counted_once: true,
        nodes: ["n252"],
        accounts: ["alice@example.com"],
        billing_kinds: ["subscription"],
        leases_in_use: 1,
      },
    ],
    presets: [
      {
        preset_id: "claude-main",
        engine_label: "claude",
        model_label: "claude-opus-5-5",
        profile: "default",
        driver: "claude",
        state: "active",
        routing_grade: "l2",
        cost_rank: 1,
        routable: true,
        cooling_until_ms: null,
      },
    ],
    counts: {
      accounts: 1,
      pools: 1,
      available_pools: 1,
      leases_in_use: 1,
      presets: 1,
      routable_presets: 1,
    },
    ...overrides,
  };
}

test("normalizeSubscriptions refuses payloads missing keep or pools", () => {
  for (const bad of [null, "html", {}, { keep: {} }, { pools: [] }]) {
    assert.throws(() => normalizeSubscriptions(bad), /not a valid subscriptions payload/);
  }
});

test("normalizeSubscriptions keeps only documented non-secret fields and masks emails", () => {
  const decoded = normalizeSubscriptions(
    payload({
      accounts: [
        {
          account_id: "alice@example.com",
          provider: "anthropic",
          billing_kind: "subscription",
          status: "active",
          token: "sk-ant-raw",
          secret: "raw-secret",
          credential: "raw-credential",
          api_key: "raw-key",
          updated_at_ms: now,
        },
      ],
    }),
  );
  const text = JSON.stringify(decoded);
  assert.equal(decoded.read_only, true);
  assert.equal(decoded.accounts.length, 1);
  assert.equal(decoded.accounts[0].account_id, "a***@example.com");
  assert.equal(decoded.pools[0].accounts[0], "a***@example.com");
  for (const forbidden of [
    "sk-ant-raw",
    "raw-secret",
    "raw-credential",
    "raw-key",
    "alice@example.com",
    '"token"',
    '"secret"',
    '"credential"',
    '"api_key"',
  ]) {
    assert.equal(text.includes(forbidden), false, `${forbidden} survived decoder`);
  }
  assert.equal(decoded.keep.node, "n252");
  assert.equal(decoded.keep.leases.length, 1);
  assert.equal(decoded.presets[0].preset_id, "claude-main");
  assert.equal(decoded.counts.routable_presets, 1);
});

test("malformed account, pool, and preset entries are dropped fail-closed", () => {
  const decoded = normalizeSubscriptions(
    payload({
      accounts: [{ account_id: "", provider: "anthropic" }, { account_id: "x" }],
      pools: [{ id: "" }, { id: "valid-pool", provider: "google", available: false, availability: "unavailable" }],
      presets: [{ preset_id: "" }, { preset_id: "p1", engine_label: "claude", model_label: "opus", state: "active", routable: true }],
    }),
  );
  assert.equal(decoded.accounts.length, 0);
  assert.equal(decoded.pools.length, 1);
  assert.equal(decoded.pools[0].id, "valid-pool");
  assert.equal(decoded.presets.length, 1);
  assert.equal(decoded.presets[0].preset_id, "p1");
});

test("availability, pool summary, masking, and micro-USD helpers format honestly", () => {
  assert.equal(availabilityText("available", null, "en"), "available");
  assert.equal(availabilityText("unavailable", "Keep agent unreachable", "en"), "unavailable: Keep agent unreachable");
  assert.equal(availabilityTone("available"), "text-success");
  assert.equal(availabilityTone("unavailable"), "text-warning");

  const decoded = normalizeSubscriptions(payload());
  assert.equal(poolsSummary(decoded.pools, "en"), "1 quota pool, 1 available");
  assert.equal(poolsSummary(decoded.pools, "zh"), "1 个额度池，1 个可用");

  assert.equal(maskAccount("alice@example.com"), "a***@example.com");
  assert.equal(maskAccount("abcdef"), "ab***f");
  assert.equal(maskAccount("abc"), "***");
  assert.equal(maskAccount(null), null);

  assert.equal(formatMicroUsd(1_250_000), "$1.25");
  assert.equal(formatMicroUsd(0), "$0.00");
  assert.equal(formatMicroUsd(null), "—");
});

test("subscriptions endpoint is never cached in browser snapshot storage", () => {
  assert.equal(SUBSCRIPTIONS_URL, "/api/subscriptions");
  assert.equal(isSnapshotAllowed("/api/subscriptions"), false);
});

test("SubscriptionsView is strictly read-only with zero fake forms or mutation controls", () => {
  const viewSrc = readFileSync(new URL("../src/components/subscriptions/SubscriptionsView.tsx", import.meta.url), "utf8");
  for (const forbidden of [
    "Keep 条目 ID",
    "default, cheap",
    "DiscoverPanel",
    "connectKeep",
    "discoverSubscriptions",
    "revokeSubscription",
    "verifySubscription",
    "reauthSubscription",
    "<input",
    "<select",
  ]) {
    assert.equal(viewSrc.includes(forbidden), false, `SubscriptionsView must not contain fake control: ${forbidden}`);
  }
});
