import assert from "node:assert/strict";
import { test } from "node:test";

import type { GradingCatalog } from "../src/grading.ts";
import type { Mission } from "../src/missions.ts";
import {
  acceptPolicyLabel,
  composeNewChatDispatch,
  deriveProjectPolicy,
  policyErrorText,
  resolveEffectiveChatPolicy,
} from "../src/projectPolicy.ts";

function missionFixture(overrides: Partial<Mission> = {}): Mission {
  return {
    id: 4,
    text: "Ship five-entry daily web workflow",
    origin: "human",
    sources: ["repo:spawn"],
    state: "active",
    summary: null,
    gate: "/gate/web",
    accept: "review",
    budget: { minutes: 45, tool_calls: 120 },
    baseline: null,
    hold: null,
    halted: null,
    halt: null,
    paused: null,
    objectives: { resident: "web-lead", backlog: "web" },
    created_at_ms: 1_700_000_000_000,
    updated_at_ms: 1_700_000_001_000,
    tasks: [],
    ...overrides,
  };
}

function catalogFixture(): GradingCatalog {
  return {
    presets: [
      {
        preset_id: "claude-main",
        engine_label: "claude",
        model_label: "opus",
        model_profile: "default",
        execution_profile: null,
        profile: "default",
        driver: "claude",
        label_only: false,
        cost_rank: 1,
        state: "active",
        raw_state: "active",
        onboarded_grade: "l2",
        calibrated_grade: "l2",
        locked_grade: null,
        routing_grade: "l2",
        tier_role: "default_t2",
        reprobe_due: false,
        window_start_ms: null,
      },
      {
        preset_id: "ungraded-draft",
        engine_label: "codex",
        model_label: "draft",
        model_profile: "draft",
        execution_profile: null,
        profile: "draft",
        driver: "codex",
        label_only: false,
        cost_rank: 2,
        state: "active",
        raw_state: "active",
        onboarded_grade: null,
        calibrated_grade: null,
        locked_grade: null,
        routing_grade: null,
        tier_role: null,
        reprobe_due: false,
        window_start_ms: null,
      },
    ],
  };
}

test("new chat inherits project policy by default and filters routable presets", () => {
  const inherited = deriveProjectPolicy(missionFixture(), catalogFixture());
  assert.equal(inherited.projectId, 4);
  assert.equal(inherited.acceptMode, "review");
  assert.equal(inherited.gate, "/gate/web");
  assert.equal(inherited.budgetMinutes, 45);
  assert.equal(inherited.budgetToolCalls, 120);
  assert.equal(inherited.resident, "web-lead");
  assert.deepEqual(inherited.routablePresets, ["claude-main"]);
  assert.equal(acceptPolicyLabel(inherited.acceptMode, "zh"), "评审后门禁");
  assert.equal(acceptPolicyLabel(inherited.acceptMode, "en"), "Review, then gate");

  const effective = resolveEffectiveChatPolicy(inherited, {}, { kind: "operator" });
  assert.equal(effective.canOverride, true);
  assert.equal(effective.canSubmit, true);
  assert.deepEqual(effective.overriddenFields, []);
  assert.equal(effective.error, null);
  assert.equal(effective.budgetMinutes, 45);
});

test("operator overrides within project ceiling succeed and compose deterministic dispatch", () => {
  const inherited = deriveProjectPolicy(missionFixture(), catalogFixture());
  const effective = resolveEffectiveChatPolicy(
    inherited,
    { deliveryMode: "queue", budgetMinutes: 30, presetId: "claude-main" },
    { kind: "operator" },
  );
  assert.equal(effective.canSubmit, true);
  assert.equal(effective.error, null);
  assert.deepEqual(effective.overriddenFields, ["deliveryMode", "budgetMinutes", "presetId"]);

  const dispatch = composeNewChatDispatch("Implement five entries", effective);
  assert.equal(dispatch.mode, "queue");
  assert.equal(dispatch.context?.kind, "mission");
  assert.equal(dispatch.context?.id, 4);
  assert.ok(dispatch.text.startsWith("[policy-override: preset=claude-main, budget_min=30]\n"));
  assert.ok(dispatch.text.endsWith("Implement five entries"));
});

test("overrides exceeding project ceiling or naming unroutable presets are blocked", () => {
  const inherited = deriveProjectPolicy(missionFixture(), catalogFixture());

  const overBudget = resolveEffectiveChatPolicy(
    inherited,
    { budgetMinutes: 60 },
    { kind: "operator" },
  );
  assert.equal(overBudget.canSubmit, false);
  assert.deepEqual(overBudget.error, {
    kind: "budget_exceeds_project",
    requested: 60,
    ceiling: 45,
  });
  assert.ok(policyErrorText(overBudget.error!, "zh").includes("45"));

  const unknownPreset = resolveEffectiveChatPolicy(
    inherited,
    { presetId: "ungraded-draft" },
    { kind: "operator" },
  );
  assert.equal(unknownPreset.canSubmit, false);
  assert.deepEqual(unknownPreset.error, { kind: "unknown_preset", presetId: "ungraded-draft" });
});

test("read-only viewer role can inspect inherited policy but cannot override or submit", () => {
  const inherited = deriveProjectPolicy(missionFixture(), catalogFixture());
  const viewerRole = { kind: "viewer" as const, expiresAtMs: 1_800_000_000_000 };

  const inspectOnly = resolveEffectiveChatPolicy(inherited, {}, viewerRole);
  assert.equal(inspectOnly.canOverride, false);
  assert.equal(inspectOnly.canSubmit, false);
  assert.equal(inspectOnly.error, null);

  const attemptOverride = resolveEffectiveChatPolicy(
    inherited,
    { budgetMinutes: 20, deliveryMode: "steer" },
    viewerRole,
  );
  assert.equal(attemptOverride.canOverride, false);
  assert.equal(attemptOverride.canSubmit, false);
  assert.deepEqual(attemptOverride.error, { kind: "read_only" });
  assert.equal(attemptOverride.budgetMinutes, 45);
  assert.equal(attemptOverride.deliveryMode, "auto");
});
