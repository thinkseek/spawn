import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  approvePublishPayload,
  describeTrigger,
  formatUsdMicros,
  isDraftAwaitingPublishDecision,
  normalizeAutomationsBoard,
} from "../src/automations.ts";
import { hashFor, routeFromHash } from "../src/navigation.ts";

test("automation hash route round-trips cleanly", () => {
  assert.deepEqual(routeFromHash("#/automation"), { view: "automation", detail: null });
  assert.equal(hashFor({ view: "automation", detail: null }), "#/automation");
});

test("normalizeAutomationsBoard normalizes schedules, timeline, cost, deliverables, and decisions", () => {
  const board = normalizeAutomationsBoard({
    automations: [
      {
        id: 7,
        mission_id: 2,
        project_boundary: "mission:2:abc",
        name: "Nightly audit",
        brief: "Run overnight checks",
        trigger_spec: {
          kind: "schedule",
          cron: "0 2 * * *",
          timezone: "America/New_York",
          misfire: { kind: "catch_up_once" },
        },
        timezone: "America/New_York",
        misfire_policy: { kind: "catch_up_once" },
        delivery_target: { kind: "outbound_channel", channel: "sandbox_sink", recipient: "test@example.invalid" },
        paid_auth: { kind: "subscription_only" },
        outbound_auth: { kind: "draft_only" },
        state: { kind: "active" },
        generation: 1,
        auth_epoch: 1,
        rounds_completed: 1,
        spent_usd_micros: 125_000,
        next_due_ms: 1_770_000_000_000,
      },
    ],
    timeline: [
      {
        run_id: 11,
        automation_id: 7,
        automation_name: "Nightly audit",
        mission_id: 2,
        task_id: 42,
        trigger_kind: "schedule",
        dedup_key: "schedule:7:2026-05-10T02:00@America/New_York",
        slot_label: "2026-05-10T02:00@America/New_York",
        status: "completed",
        cost_usd_micros: 125_000,
        billing: "subscription",
        deliverable_ref: "mission:2/task:42",
        outbound_state: { kind: "draft_ready", draft_ref: "mission:2/task:42", created_at_ms: 1_770_000_000_000 },
        decision_needed: "draft ready; publish requires separate outbound authorization",
        started_at_ms: 1_770_000_000_000,
        finished_at_ms: 1_770_000_060_000,
      },
    ],
    summary: {
      total_runs: 1,
      completed_runs: 1,
      blocked_runs: 0,
      cancelled_runs: 0,
      total_cost_usd_micros: 125_000,
      paid_cost_usd_micros: 0,
      deliverables: [
        {
          run_id: 11,
          automation_id: 7,
          task_id: 42,
          deliverable_ref: "mission:2/task:42",
          outbound_state: { kind: "draft_ready", draft_ref: "mission:2/task:42", created_at_ms: 1_770_000_000_000 },
        },
      ],
      decisions_needed: [
        {
          automation_id: 7,
          run_id: 11,
          category: "draft_awaiting_publish",
          summary: "draft ready; publish requires separate outbound authorization",
          at_ms: 1_770_000_060_000,
        },
      ],
    },
  });

  assert.equal(board.automations.length, 1);
  assert.equal(board.summary.completed_runs, 1);
  assert.equal(board.summary.deliverables.length, 1);
  assert.equal(board.summary.decisions_needed.length, 1);
  assert.equal(formatUsdMicros(board.summary.total_cost_usd_micros), "$0.1250");
  assert.match(describeTrigger(board.automations[0].trigger_spec), /America\/New_York/);
  assert.equal(
    describeTrigger({
      kind: "long_running",
      limits: {
        max_rounds: 5,
        max_spend_usd_micros: 2_000_000,
        max_wall_clock_ms: 3_600_000,
        progress_check_every_ms: 300_000,
      },
    }),
    "long-run max 5 rounds / $2.0000",
  );
});

test("approve_publish action targets draft_awaiting_publish decisions with concrete run_id and obeys canMutate", () => {
  assert.deepEqual(approvePublishPayload(11), { op: "approve_publish", run_id: 11 });
  assert.equal(
    isDraftAwaitingPublishDecision({
      automation_id: 7,
      run_id: 11,
      category: "draft_awaiting_publish",
      summary: "draft ready",
      at_ms: 1_770_000_060_000,
    }),
    true,
  );
  assert.equal(
    isDraftAwaitingPublishDecision({
      automation_id: 7,
      run_id: null,
      category: "draft_awaiting_publish",
      summary: "missing run_id",
      at_ms: 1_770_000_060_000,
    }),
    false,
  );
  assert.equal(
    isDraftAwaitingPublishDecision({
      automation_id: 7,
      run_id: 11,
      category: "budget_exhausted",
      summary: "other category",
      at_ms: 1_770_000_060_000,
    }),
    false,
  );

  const viewSrc = readFileSync(new URL("../src/components/automations/AutomationsView.tsx", import.meta.url), "utf8");
  assert.ok(viewSrc.includes("approveAutomationPublish("), "AutomationsView wires approve_publish API");
  assert.ok(viewSrc.includes("canMutate && isDraftAwaitingPublishDecision(item)"), "approve_publish button is gated on canMutate");
});
