import assert from "node:assert/strict";
import { test } from "node:test";

import type { NeedItem } from "../src/home.ts";
import {
  buildStatusBrief,
  buildTriageModel,
  classifyApprovalBoundary,
  classifyNeedBoundary,
  evaluateAgentCadence,
  type TriageApprovalLike,
} from "../src/triage.ts";

const NOW = 1_795_000_000_000;

function need(fields: Partial<NeedItem> & { key: string; title: string }): NeedItem {
  return {
    tone: "act",
    detail: null,
    since_ms: NOW - 60_000,
    command: null,
    session: null,
    ...fields,
  };
}

function approval(fields: Partial<TriageApprovalLike> & { id: string; label: string }): TriageApprovalLike {
  return {
    kind: "permission",
    session_id: "sess_1",
    agent_id: "worker-1",
    summary: null,
    excerpt: "",
    options: [{ id: "allow", label: "Allow", danger: false, action: "allow" }],
    resume: null,
    judgement: null,
    detected_at_ms: NOW - 30_000,
    ...fields,
  };
}

test("classifyApprovalBoundary separates 5 mandatory boundaries & interrupt vs inbox tiers", () => {
  assert.deepEqual(
    classifyApprovalBoundary(
      approval({
        id: "a1",
        label: "Confirm DROP TABLE in prod",
        options: [{ id: "drop", label: "Drop prod table", danger: true, action: "allow" }],
      }),
    ),
    { boundary: "risk", tier: "interrupt" },
  );

  assert.deepEqual(
    classifyApprovalBoundary(
      approval({
        id: "a2",
        kind: "mission_halted",
        session_id: null,
        label: "Mission #4 halted on missing fixture",
        resume: { mission: 4, halt: 99 },
      }),
    ),
    { boundary: "stall", tier: "interrupt" },
  );

  assert.deepEqual(
    classifyApprovalBoundary(
      approval({
        id: "a3",
        kind: "choice",
        label: "Pick architecture approach for auth cache",
        summary: "Option A vs Option B conflict",
      }),
    ),
    { boundary: "tradeoff", tier: "inbox" },
  );

  assert.deepEqual(
    classifyApprovalBoundary(
      approval({
        id: "a4",
        label: "Test assertion tampered or skipped",
      }),
    ),
    { boundary: "verify", tier: "interrupt" },
  );

  assert.deepEqual(
    classifyApprovalBoundary(
      approval({
        id: "a5",
        label: "Waiting external legal sign-off for release",
      }),
    ),
    { boundary: "org", tier: "inbox" },
  );
});

test("buildTriageModel deduplicates overlapping items, absorbs low-noise signals, coalesces bursts, and protects risk from snooze", () => {
  const appHalted = approval({
    id: "halt_4",
    kind: "mission_halted",
    session_id: null,
    agent_id: null,
    label: "Mission #4 halted",
    resume: { mission: 4, halt: 99 },
  });
  const appChoice = approval({
    id: "choice_w1",
    kind: "choice",
    session_id: "sess_w1",
    agent_id: "worker-1",
    label: "Choose DB index strategy",
  });

  const needs: NeedItem[] = [
    // Overlaps with appHalted -> deduplicated into absorbedCount
    need({
      key: "halted:4",
      title: "Mission #4 halted",
      resume: { mission: 4, halt: 99 },
    }),
    // Overlaps with appChoice -> deduplicated into absorbedCount
    need({
      key: "question:sess_w1",
      title: "Choose DB index",
      session: "sess_w1",
    }),
    // Burst of 2 stall signals on sess_w2 -> coalesced to 1 entry
    need({
      key: "alert:task_stalled:101",
      alertKind: "task_stalled",
      title: "Task stalled",
      detail: "waiting 45m",
      session: "sess_w2",
    }),
    need({
      key: "attention:loop:sess_w2",
      title: "Stuck loop",
      detail: "retried Build.kt 4x",
      session: "sess_w2",
    }),
    // Risk alert -> cannot be suppressed by snooze!
    need({
      key: "alert:prod_write:202",
      title: "Production deploy credentials requested",
      detail: "Needs approval",
    }),
  ];

  const allNeeds: NeedItem[] = [
    ...needs,
    need({ key: "alert:mission_idle:9", alertKind: "mission_idle", tone: "know", title: "Idle mission" }),
    need({ key: "attention:told:w9", tone: "know", title: "Already told supervisor" }),
  ];

  const snoozedId = "need:stall:session:sess_w2";
  const model = buildTriageModel({
    needs,
    allNeeds,
    approvals: [appHalted, appChoice],
    freshnessLevel: "fresh",
    snoozedUntilByKey: {
      [snoozedId]: NOW + 10 * 60_000,
      "need:risk:key:alert:prod_write:202": NOW + 10 * 60_000, // ignored for risk
    },
    nowMs: NOW,
    locale: "zh",
  });

  assert.equal(model.absorbedCount, 4); // 2 overlapping + 2 extra know-only
  assert.equal(model.coalescedCount, 1); // sess_w2's 2 signals merged
  assert.equal(model.snoozedCount, 1); // sess_w2 snoozed cleanly
  assert.equal(model.totalCount, 3); // prod risk + halt_4 + choice_w1
  assert.equal(model.interruptCount, 2); // prod risk + halt_4
  assert.equal(model.items[0].boundary, "risk");
  assert.equal(model.items[1].boundary, "stall");
  assert.equal(model.items[2].boundary, "tradeoff");
  assert.equal(model.byBoundary.risk, 1);
  assert.equal(model.byBoundary.stall, 1);
  assert.equal(model.byBoundary.tradeoff, 1);
});

test("buildTriageModel emits control:frozen interrupt when freshness stalls & classifies verify/org needs", () => {
  const nVerify = need({ key: "alert:validator_defect:1", alertKind: "validator_defect", title: "Validator defect: test skipped" });
  const nOrg = need({ key: "hold:5", title: "Source hold expiring" });
  assert.equal(classifyNeedBoundary(nVerify).boundary, "verify");
  assert.equal(classifyNeedBoundary(nOrg).boundary, "org");

  const model = buildTriageModel({
    needs: [nVerify, nOrg],
    approvals: [],
    freshnessLevel: "frozen",
    nowMs: NOW,
    locale: "en",
  });
  assert.equal(model.interruptItems.some((item) => item.id === "control:frozen"), true);
  assert.equal(model.totalCount, 3);
});

test("evaluateAgentCadence distinguishes active flow, quiet-long stall suspect, and idle", () => {
  const flowing = evaluateAgentCadence(
    {
      live: true,
      state: "WORKING",
      state_since_ms: NOW - 15 * 60_000,
      last_event_at_ms: NOW - 45_000,
      silence_ms: null,
      liveness_state: "active_heartbeat",
      activity: {
        current_tool: "Bash",
        current_tool_summary: "cargo test",
        jobs: [],
        last_event_name: "tool.started",
        last_event_at_ms: NOW - 45_000,
        turn_open: true,
        turn_at_ms: NOW - 45_000,
        event_count: 10,
        tool_calls: 2,
        executions: 1,
      },
    },
    NOW,
    "zh",
  );
  assert.equal(flowing.status, "flowing");
  assert.equal(flowing.label, "节拍正常");

  const quietLong = evaluateAgentCadence(
    {
      live: true,
      state: "WORKING",
      state_since_ms: NOW - 25 * 60_000,
      last_event_at_ms: NOW - 14 * 60_000,
      silence_ms: 14 * 60_000,
      liveness_state: "loop_stalled",
      activity: {
        current_tool: null,
        current_tool_summary: null,
        jobs: [],
        last_event_name: "screen.observed",
        last_event_at_ms: NOW - 14 * 60_000,
        turn_open: true,
        turn_at_ms: NOW - 20 * 60_000,
        event_count: 12,
        tool_calls: 3,
        executions: 1,
      },
    },
    NOW,
    "en",
  );
  assert.equal(quietLong.status, "quiet_long");
  assert.equal(quietLong.label, "quiet 14m");
});

test("buildStatusBrief emits concise bilingual status updates", () => {
  const triage = buildTriageModel({
    needs: [],
    approvals: [],
    freshnessLevel: "fresh",
    nowMs: NOW,
    locale: "zh",
  });
  const brief = buildStatusBrief({
    status: {
      tone: "healthy",
      nodesOnline: 2,
      nodesTotal: 2,
      alwaysOnUp: 1,
      alwaysOnTotal: 1,
      restarts24h: 0,
      agentsLive: 3,
      agentsTotal: 4,
      workingCount: 2,
      waitingCount: 1,
      blockedCount: 0,
      memoryUsedPct: 42,
      memoryAvailBytes: 8e9,
      tightestDiskLabel: "workspace",
      tightestDiskFreeBytes: 60e9,
      diskLowCount: 0,
      haltedMissions: 0,
      actionCount: 0,
    },
    progress: {
      rows: [],
      openMissions: 2,
      closedMissions: 1,
      totalTasks: 10,
      completedTasks: 7,
      inFlightTasks: 3,
      blockedTasks: 0,
      landedToday: 4,
      overallPct: 70,
    },
    triage,
    digest: null,
    locale: "zh",
  });
  assert.match(brief, /70%/);
  assert.match(brief, /当前无待拍板/);
});
