import assert from "node:assert/strict";
import { test } from "node:test";

import {
  buildStatusBrief,
  formatCadenceLabel,
  projectTriageView,
  type ServerTriage,
} from "../src/triage.ts";

const NOW = 1_795_000_000_000;

function serverTriageSample(): ServerTriage {
  return {
    items: [
      {
        id: "approval:a_risk",
        source: "approval",
        boundary: "risk",
        tier: "interrupt",
        title: "worker-1 · Run shell command",
        detail: "rm -rf target",
        full: "rm -rf target",
        since_ms: NOW - 120_000,
        session: "sess_1",
        command: null,
        resume: null,
        coalesced_count: 1,
        extra_details: [],
        can_snooze: false,
      },
      {
        id: "need:stall:session_w1",
        source: "need",
        boundary: "stall",
        tier: "interrupt",
        title: "Agent loop stalled",
        detail: "worker-2",
        full: null,
        since_ms: NOW - 90_000,
        session: "session_w1",
        command: "spawn alert judge k1 false|stale|duplicate",
        resume: null,
        coalesced_count: 2,
        extra_details: ["Loop stalled follow-up"],
        can_snooze: true,
      },
      {
        id: "approval:a_tradeoff",
        source: "approval",
        boundary: "tradeoff",
        tier: "inbox",
        title: "worker-3 · Architecture choice",
        detail: "Cache backend selection",
        full: null,
        since_ms: NOW - 60_000,
        session: "sess_3",
        command: null,
        resume: null,
        coalesced_count: 1,
        extra_details: [],
        can_snooze: true,
      },
    ],
    total_count: 3,
    interrupt_count: 2,
    absorbed_count: 4,
    coalesced_count: 1,
    by_boundary: {
      risk: 1,
      stall: 1,
      verify: 0,
      tradeoff: 1,
      org: 0,
    },
  };
}

test("projectTriageView projects server triage, respects 30m snooze, and protects risk from snooze", () => {
  const sample = serverTriageSample();

  const unsnoozed = projectTriageView({
    serverTriage: sample,
    freshnessLevel: "fresh",
    nowMs: NOW,
    locale: "zh",
  });
  assert.equal(unsnoozed.totalCount, 3);
  assert.equal(unsnoozed.interruptCount, 2);
  assert.equal(unsnoozed.inboxItems.length, 1);
  assert.equal(unsnoozed.absorbedCount, 4);
  assert.equal(unsnoozed.coalescedCount, 1);
  assert.equal(unsnoozed.snoozedCount, 0);
  assert.deepEqual(unsnoozed.byBoundary, {
    risk: 1,
    stall: 1,
    verify: 0,
    tradeoff: 1,
    org: 0,
  });

  // Snooze all 3 entries: non-risk entries become hidden & counted in snoozedCount,
  // while `risk` stays visible even if present in snoozedUntilByKey or flagged `can_snooze: true`.
  const riskFlagged = structuredClone(sample);
  riskFlagged.items[0].can_snooze = true;
  const snoozed = projectTriageView({
    serverTriage: riskFlagged,
    freshnessLevel: "fresh",
    snoozedUntilByKey: {
      "approval:a_risk": NOW + 600_000,
      "need:stall:session_w1": NOW + 600_000,
      "approval:a_tradeoff": NOW + 600_000,
    },
    nowMs: NOW,
    locale: "en",
  });
  assert.equal(snoozed.totalCount, 1);
  assert.equal(snoozed.interruptCount, 1);
  assert.equal(snoozed.snoozedCount, 2);
  assert.equal(snoozed.items[0].id, "approval:a_risk");
  assert.equal(snoozed.items[0].canSnooze, false);
  assert.deepEqual(snoozed.byBoundary, {
    risk: 1,
    stall: 0,
    verify: 0,
    tradeoff: 0,
    org: 0,
  });

  // Expired snoozes restore hidden entries.
  const expired = projectTriageView({
    serverTriage: sample,
    freshnessLevel: "fresh",
    snoozedUntilByKey: {
      "approval:a_tradeoff": NOW - 1,
    },
    nowMs: NOW,
    locale: "en",
  });
  assert.equal(expired.totalCount, 3);
  assert.equal(expired.snoozedCount, 0);
});

test("projectTriageView prepends non-snoozable control:frozen interrupt when snapshot stalls", () => {
  const view = projectTriageView({
    serverTriage: null,
    freshnessLevel: "frozen",
    snoozedUntilByKey: { "control:frozen": NOW + 600_000 },
    nowMs: NOW,
    locale: "zh",
  });
  assert.equal(view.totalCount, 1);
  assert.equal(view.interruptCount, 1);
  assert.equal(view.items[0].id, "control:frozen");
  assert.equal(view.items[0].boundary, "stall");
  assert.equal(view.items[0].tier, "interrupt");
  assert.equal(view.items[0].canSnooze, false);
  assert.equal(view.byBoundary.stall, 1);
});

test("formatCadenceLabel formats server-evaluated flowing, quiet_long, and idle cadence", () => {
  assert.equal(formatCadenceLabel("flowing", null, "zh"), "节拍正常");
  assert.equal(formatCadenceLabel("flowing", 10_000, "en"), "on cadence");

  assert.equal(formatCadenceLabel("quiet_long", 14 * 60_000, "en"), "quiet 14m");
  assert.equal(formatCadenceLabel("quiet_long", 14 * 60_000, "zh"), "静默 14分钟");
  assert.equal(formatCadenceLabel("quiet_long", 120 * 60_000, "en"), "quiet 2h");
  assert.equal(formatCadenceLabel("quiet_long", 120 * 60_000, "zh"), "静默 2小时");
  assert.equal(formatCadenceLabel("quiet_long", null, "en"), "quiet long");
  assert.equal(formatCadenceLabel("quiet_long", undefined, "zh"), "静默较久");

  assert.equal(formatCadenceLabel("idle", null, "en"), null);
  assert.equal(formatCadenceLabel(null, null, "zh"), null);
});

test("buildStatusBrief emits concise bilingual status updates", () => {
  const triage = projectTriageView({
    serverTriage: null,
    freshnessLevel: "fresh",
    nowMs: NOW,
    locale: "zh",
  });
  const briefZh = buildStatusBrief({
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
      primaryMemoryLow: false,
      tightestDiskLabel: "workspace",
      tightestDiskFreeBytes: 60e9,
      diskLowCount: 0,
      compute: {
        nodesTotal: 2,
        nodesOnline: 2,
        nodesLost: false,
        schedulableNodes: 2,
        coresTotal: 64,
        memAvailBytes: 128e9,
        memTotalBytes: 256e9,
        memUsedPct: 50,
        diskFreeBytes: 500e9,
        tightestDiskFreeBytes: 200e9,
        tightestDiskNode: "n1",
        diskTotalBytes: 1000e9,
        tmpfsFreeBytes: null,
        tmpfsTotalBytes: null,
        diskLow: false,
        memoryLow: false,
        primaryMemoryLow: false,
        primaryDiskLow: false,
        breakdown: [],
      },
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
  assert.match(briefZh, /70%/);
  assert.match(briefZh, /当前无待拍板/);

  const activeTriage = projectTriageView({
    serverTriage: serverTriageSample(),
    freshnessLevel: "fresh",
    nowMs: NOW,
    locale: "en",
  });
  const briefEn = buildStatusBrief({
    status: {
      tone: "attention",
      nodesOnline: 1,
      nodesTotal: 1,
      alwaysOnUp: 1,
      alwaysOnTotal: 1,
      restarts24h: 0,
      agentsLive: 2,
      agentsTotal: 2,
      workingCount: 1,
      waitingCount: 1,
      blockedCount: 0,
      memoryUsedPct: 50,
      memoryAvailBytes: 8e9,
      primaryMemoryLow: false,
      tightestDiskLabel: "workspace",
      tightestDiskFreeBytes: 60e9,
      diskLowCount: 0,
      compute: {
        nodesTotal: 1,
        nodesOnline: 1,
        nodesLost: false,
        schedulableNodes: 1,
        coresTotal: 32,
        memAvailBytes: 64e9,
        memTotalBytes: 128e9,
        memUsedPct: 50,
        diskFreeBytes: 200e9,
        tightestDiskFreeBytes: 200e9,
        tightestDiskNode: "n1",
        diskTotalBytes: 400e9,
        tmpfsFreeBytes: null,
        tmpfsTotalBytes: null,
        diskLow: false,
        memoryLow: false,
        primaryMemoryLow: false,
        primaryDiskLow: false,
        breakdown: [],
      },
      haltedMissions: 0,
      actionCount: 2,
    },
    progress: {
      rows: [],
      openMissions: 1,
      closedMissions: 0,
      totalTasks: 4,
      completedTasks: 2,
      inFlightTasks: 2,
      blockedTasks: 0,
      landedToday: 1,
      overallPct: 50,
    },
    triage: activeTriage,
    digest: null,
    locale: "en",
  });
  assert.match(briefEn, /50%/);
  assert.match(briefEn, /3 item\(s\) waiting \(2 hard blockers\)/);
});
