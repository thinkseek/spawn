import assert from "node:assert/strict";
import { test } from "node:test";

import {
  attemptOutcomeLabel,
  handlerDisplay,
  normalizeHandlerKind,
  normalizeTaskRecovery,
  recoveryToneClass,
} from "../src/taskRecovery.ts";

test("normalizeHandlerKind and handlerDisplay cover auto-retry, worker, supervisor, and human states", () => {
  const now = 1_800_000_000_000;
  const autoRetry = normalizeHandlerKind({
    kind: "auto_retry",
    next_retry_at_ms: now + 60_000,
    attempt: 1,
    max_attempts: 3,
  });
  assert.ok(autoRetry);
  assert.equal(autoRetry.kind, "auto_retry");
  const zh = handlerDisplay(autoRetry, "zh", now);
  assert.ok(zh.label.includes("自动续办 (1/3)"));
  assert.equal(recoveryToneClass(zh.tone), "bg-info-tint text-info ring-info/25");

  const worker = normalizeHandlerKind({ kind: "worker", node: "n252", engine: "claude", model: "sonnet" });
  assert.ok(worker);
  assert.ok(handlerDisplay(worker, "en", now).label.includes("n252"));

  assert.equal(normalizeHandlerKind({ kind: "bogus" }), null);
  const view = normalizeTaskRecovery({
    handler: { kind: "auto_retry", next_retry_at_ms: now + 60_000, attempt: 1, max_attempts: 3 },
    phase: { kind: "scheduled_retry", attempt: 1, max_attempts: 3, next_retry_at_ms: now + 60_000, wake_seq: 1, reason: "429" },
    attempts: [{ attempt: 1, job_id: "j1", at_ms: now, engine: null, model: null, preset_id: "p1", quota_pool: "pool-a", outcome: { kind: "rate_limited" }, reason: "429", fallback_to_preset: null, fallback_to_pool: null, next_retry_at_ms: now + 60_000 }],
    billing_reconciliation: null,
    updated_at_ms: now,
  });
  assert.ok(view);
  assert.equal(view.attempts[0].outcome.kind, "rate_limited");
  assert.equal(attemptOutcomeLabel("unknown_side_effect", "zh"), "副作用不明（待核对）");
  assert.equal(attemptOutcomeLabel("failover_dispatched", "en"), "failover dispatched");
});

test("handlerDisplay distinguishes human verification, re-auth, billing, and takeover", () => {
  const now = 1_800_000_000_000;
  const verify = handlerDisplay({ kind: "human", reason: { kind: "verify_side_effect" } }, "zh", now);
  assert.equal(verify.tone, "fail");
  assert.equal(recoveryToneClass(verify.tone), "bg-fail-tint text-destructive ring-destructive/25");

  assert.ok(
    handlerDisplay(
      { kind: "human", reason: { kind: "reauth_required", pool_id: "pool-a" } },
      "zh",
      now,
    ).label.includes("pool-a"),
  );
  const billing = handlerDisplay({ kind: "human", reason: { kind: "reconcile_billing" } }, "en", now);
  assert.equal(billing.tone, "wait");
  assert.equal(recoveryToneClass(billing.tone), "bg-wait-tint text-warning ring-warning/25");

  assert.ok(
    handlerDisplay({ kind: "human", reason: { kind: "human_takeover" } }, "zh", now).label.includes(
      "人工接管",
    ),
  );
});
