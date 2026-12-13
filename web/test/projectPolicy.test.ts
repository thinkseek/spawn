import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import type { GradingCatalog } from "../src/grading.ts";
import type { Mission } from "../src/missions.ts";
import {
  acceptPolicyLabel,
  canDispatchNewChat,
  composeNewChatDispatch,
  deriveProjectPolicy,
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

test("new chat inherits project policy read-only and filters routable presets", () => {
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
});

test("composeNewChatDispatch sends exact prompt, real mode and context with zero fake policy-override prefix", () => {
  const inherited = deriveProjectPolicy(missionFixture(), catalogFixture());
  const dispatch = composeNewChatDispatch("  Implement five entries  ", inherited, "queue");
  assert.equal(dispatch.text, "Implement five entries");
  assert.equal(dispatch.text.includes("[policy-override:"), false);
  assert.equal(dispatch.mode, "queue");
  assert.equal(dispatch.context?.kind, "mission");
  assert.equal(dispatch.context?.id, 4);

  const globalDispatch = composeNewChatDispatch("Run check", deriveProjectPolicy(null, null), "steer");
  assert.equal(globalDispatch.text, "Run check");
  assert.equal(globalDispatch.mode, "steer");
  assert.equal(globalDispatch.context, undefined);
});

test("only operator role may dispatch new chat; viewer is strictly read-only", () => {
  assert.equal(canDispatchNewChat({ kind: "operator" }), true);
  assert.equal(
    canDispatchNewChat({ kind: "viewer", expiresAtMs: 1_800_000_000_000 }),
    false,
  );
});

test("NewChatDialog removes fake policy-override UI and loads /api/grading catalog", () => {
  const src = readFileSync(new URL("../src/components/WorkspaceChrome.tsx", import.meta.url), "utf8");
  for (const forbidden of [
    "toggle-policy-override",
    "override-budget",
    "override-preset",
    "[policy-override:",
    "policy-override-error",
  ]) {
    assert.equal(src.includes(forbidden), false, `WorkspaceChrome must not contain ${forbidden}`);
  }
  assert.ok(src.includes("fetchGrading("), "NewChatDialog fetches /api/grading when opened");
  assert.ok(src.includes('data-testid="new-chat-delivery"'), "real MasterBody.mode selector stays wired");
});
