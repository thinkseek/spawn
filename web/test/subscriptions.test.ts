import assert from "node:assert/strict";
import { test } from "node:test";

import { isSnapshotAllowed } from "../src/snapshotCache.ts";
import {
  accountText,
  availabilityText,
  maskAccount,
  modelsText,
  nextProbeText,
  normalizeCandidates,
  normalizeSubscriptions,
  planText,
  poolsSummary,
  quotaText,
  sharedPoolText,
  slotsText,
  type Subscription,
} from "../src/subscriptions.ts";

const now = 1_797_126_862_941;

function subscription(overrides: Record<string, unknown> = {}) {
  return {
    id: "anthropic-cli-0123456789ab",
    provider: "anthropic",
    source: "cli",
    auth_method: "oauth_token",
    engine: "claude",
    label: "Claude Code (claude)",
    account: "a***@example.com",
    identity: "unknown",
    plan: null,
    allowed_models: [],
    presets: ["default", "cheap"],
    pool_id: "anthropic:cli:claude:unidentified",
    shared_pool: false,
    node: null,
    state: "active",
    availability: "available",
    unavailable_reason: null,
    quota: {
      source: "cli-status",
      status: "unknown",
      available: null,
      observed_at_ms: now,
      next_probe_at_ms: now + 300_000,
      detail: "no official quota interface: the amount is unknown",
    },
    slots: { in_use: 0, limit: 1, check: "ok" },
    leases: [],
    observed_at_ms: now,
    next_probe_at_ms: now + 300_000,
    created_at_ms: now,
    updated_at_ms: now,
    revoked_at_ms: null,
    ...overrides,
  };
}

function payload(subscriptions: unknown[] = [subscription()], pools: unknown[] = []) {
  return {
    generated_at_ms: now,
    storage: { durable: true, error: null },
    sources: {
      keep: {
        available: true,
        reason: null,
        node: "n252",
        last_contact_ms: now,
        clock_skew_ms: 0,
        stale: false,
        leases: [],
      },
      cli: {
        interfaces: [
          {
            engine: "claude",
            provider: "anthropic",
            title: "Claude Code",
            status: "supported",
            paid: false,
            sign_in: "claude auth login",
          },
        ],
      },
    },
    subscriptions,
    pools,
    counts: { subscriptions: subscriptions.length, pools: pools.length, available_pools: 0, leases_in_use: 0 },
    keep_node: "n252",
  };
}

test("normalizeSubscriptions refuses a shape without its two lists", () => {
  for (const bad of [null, "html", {}, { subscriptions: [] }, { pools: [] }]) {
    assert.throws(() => normalizeSubscriptions(bad), /not a valid subscriptions payload/);
  }
});

test("normalizeSubscriptions keeps only the documented fields", () => {
  const decoded = normalizeSubscriptions(
    payload([
      subscription({
        token: "sk-ant-raw",
        secret: "raw-secret",
        credential: "raw-credential",
        api_key: "raw-key",
        account: "alice@example.com",
      }),
    ]),
  );
  const text = JSON.stringify(decoded);
  assert.equal(decoded.subscriptions.length, 1);
  assert.equal(decoded.subscriptions[0].account, "a***@example.com");
  for (const forbidden of ["sk-ant-raw", "raw-secret", "raw-credential", "raw-key", "alice@example.com", '"token"', '"secret"', '"credential"', '"api_key"']) {
    assert.equal(text.includes(forbidden), false, `${forbidden} survived the decoder`);
  }
  assert.equal(decoded.keep.node, "n252");
  assert.equal(decoded.keep.available, true);
  assert.equal(decoded.cli[0].sign_in, "claude auth login");
  assert.equal(decoded.counts.subscriptions, 1);
});

test("a malformed row is dropped, not shown as a blank subscription", () => {
  const decoded = normalizeSubscriptions(payload([{ id: "", provider: "anthropic" }, { id: "x" }, subscription()]));
  assert.equal(decoded.subscriptions.length, 1);
  assert.equal(decoded.subscriptions[0].id, "anthropic-cli-0123456789ab");
});

test("a shared pool says it counts once", () => {
  const decoded = normalizeSubscriptions(
    payload(
      [subscription({ shared_pool: true })],
      [
        {
          id: "anthropic:cli:claude:unidentified",
          provider: "anthropic",
          available: true,
          availability: "available",
          unavailable_reason: null,
          counted_once: true,
          presets: ["default", "cheap"],
          subscriptions: ["one", "two"],
          nodes: ["n252"],
          slots: { in_use: 1, limit: 1, check: "full" },
        },
      ],
    ),
  );
  const pool = decoded.pools[0];
  assert.equal(sharedPoolText(pool, "en"), "2 subscriptions on this one pool count once");
  assert.equal(poolsSummary(decoded.pools, "en"), "1 quota pools, 1 available (1 shared by several presets, counted once)");
  assert.equal(sharedPoolText({ ...pool, subscriptions: ["one"] }, "en"), "");
});

test("availability never reads as available when it is not", () => {
  assert.equal(availabilityText("available", null, "en"), "available");
  assert.equal(availabilityText("expired", null, "zh"), "已过期");
  assert.equal(availabilityText("unavailable", "revoked", "en"), "unavailable: revoked");
  assert.equal(availabilityText("unknown", "not observed yet", "en"), "unknown: not observed yet");
  assert.equal(availabilityText("unknown", null, "en"), "unknown");
});

test("unknown quota, plan and models say unknown, never a number", () => {
  const one = normalizeSubscriptions(payload()).subscriptions[0];
  assert.equal(quotaText(one.quota, "en"), "quota unknown");
  assert.equal(one.quota.available, null);
  assert.equal(planText(null, "en"), "unknown");
  assert.equal(modelsText([], "en"), "unknown (no official list probed)");
  assert.equal(modelsText(["claude-opus-5-5"], "en"), "claude-opus-5-5");
});

test("concurrency reads the slot check", () => {
  const one = normalizeSubscriptions(payload()).subscriptions[0];
  assert.equal(slotsText(one.slots, "en"), "0/1 in use");
  assert.equal(slotsText({ in_use: 1, limit: 1, check: "full" }, "zh"), "并发 1/1（已满）");
  assert.equal(slotsText({ in_use: 2, limit: 1, check: "over_capacity" }, "en"), "2/1 in use (over the granted slots)");
  assert.equal(slotsText({ in_use: 2, limit: null, check: "unknown" }, "en"), "2 in use (limit unknown)");
  assert.equal(slotsText({ in_use: 1, limit: 2, check: "unknown" }, "en"), "1/2 in use (not observed)");
});

test("the next probe is said in the page's words", () => {
  assert.equal(nextProbeText(now + 30_000, now, "en"), "in 30s");
  assert.equal(nextProbeText(now + 120_000, now, "en"), "in 2m");
  assert.equal(nextProbeText(null, now, "en"), "verify to collect");
  assert.equal(nextProbeText(now, now, "zh"), "现在");
});

test("an account is masked again on the page and an unknown one is said so", () => {
  assert.equal(maskAccount("alice@example.com"), "a***@example.com");
  assert.equal(maskAccount("a***@example.com"), "a***@example.com");
  assert.equal(maskAccount("abcdef"), "ab***f");
  assert.equal(maskAccount("abc"), "***");
  assert.equal(maskAccount(null), null);
  const unknown = normalizeSubscriptions(payload([subscription({ account: null })])).subscriptions[0] as Subscription;
  assert.equal(accountText(unknown, "en"), "account unknown");
});

test("the subscription answer is never written to browser storage", () => {
  assert.equal(isSnapshotAllowed("/api/subscriptions"), false);
  assert.equal(isSnapshotAllowed("/api/subscriptions/connect"), false);
  assert.equal(isSnapshotAllowed("/api/subscriptions/discover"), false);
});

test("normalizeCandidates keeps only the discovery fields", () => {
  const candidates = normalizeCandidates({
    probed_at_ms: now,
    candidates: [
      {
        id: "anthropic:cli:claude",
        engine: "claude",
        provider: "anthropic",
        supported: true,
        paid: false,
        logged_in: true,
        auth_method: "oauth_token",
        account: "bob@example.com",
        plan: "max",
        expires_at_ms: null,
        detail: null,
        sign_in: "claude auth login",
        token: "raw",
      },
    ],
  });
  assert.equal(candidates.length, 1);
  assert.equal(candidates[0].account, "b***@example.com");
  assert.equal(candidates[0].logged_in, true);
  assert.equal(JSON.stringify(candidates).includes("raw"), false);
});
