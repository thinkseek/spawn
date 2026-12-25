import assert from "node:assert/strict";
import { test } from "node:test";

import { cardFromHash, formatCost, normalizeCard } from "../src/push.ts";

test("normalizeCard accepts only safe terminal payloads", () => {
  const card = normalizeCard({
    title: "Task #1 landed",
    status: "delivered",
    cost_micro_usd: 1234567,
    link: "/#/missions?task=1",
    session_id: "s1",
  });
  assert.equal(card?.status, "delivered");
  assert.equal(card?.cost_micro_usd, 1234567);
  assert.equal(normalizeCard({ status: "nope" }), null);
  assert.equal(normalizeCard("raw"), null);
  // Titles are clipped and non-hash links fall back to missions.
  const clipped = normalizeCard({ title: "x".repeat(200), status: "failed", link: "https://evil.example" });
  assert.equal(clipped?.title.length, 120);
  assert.equal(clipped?.link, "/#/missions");
});

test("card payload round-trips through the hash parser", () => {
  const card = normalizeCard({
    title: "Mission #7 needs a decision",
    status: "needs_decision",
    cost_micro_usd: null,
    link: "/#/inbox/halted:7",
  });
  const href = `#/push?p=${encodeURIComponent(JSON.stringify(card))}`;
  assert.deepEqual(cardFromHash(href), card);
});

test("formatCost renders micro-USD", () => {
  assert.equal(formatCost(1_000_000, "en"), "cost $1.0000");
  assert.equal(formatCost(null, "zh"), "成本未知");
});
