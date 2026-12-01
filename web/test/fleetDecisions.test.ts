import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import { snapshotFreshness } from "../src/ordering.ts";
import { decisionsFromApi, decisionsFromHealth } from "../src/fleetDecisions.ts";
import { liveScreen, paneIntervalMs } from "../src/agentStatus.ts";


const health = {
  last_hour: {
    judgements: 9,
    by_judge: { rules: 7, jev: 1, other: 1 },
    judge_unavailable: 1,
    model_latency_p50_ms: 1200,
    disagreements: 2,
    tool_calls: 140,
    failures: 3,
  },
  ladder_24h: { rules: 300, model: 20, dispatcher: 40, supervisor: 5, human: 2, liveness: 1 },
  ladder_extra: [["owner_gate", 4]] as Array<[string, number]>,
  agent_hours_24h: 40,
  human_per_agent_hour: 0.05,
};

test("the last hour's judgements: who judged, Jev's share, its misses", () => {
  const { judgements } = decisionsFromHealth(health);
  assert.equal(judgements.window, "last hour");
  assert.deepEqual([judgements.total, judgements.rules, judgements.jev, judgements.other], [9, 7, 1, 1]);
  assert.equal(judgements.jevShare, 1 / 9);
  assert.deepEqual([judgements.unavailable, judgements.disagreed, judgements.jevP50Ms], [1, 2, 1200]);
});

test("a judge count above the total counts, as the strip did", () => {
  const { judgements } = decisionsFromHealth({ ...health, last_hour: { ...health.last_hour, judgements: 5 } });
  assert.equal(judgements.total, 9);
  assert.equal(decisionsFromHealth({ ...health, last_hour: { ...health.last_hour, judgements: 0, by_judge: {} } }).judgements.jevShare, null);
});

test("the 24 h ladder: every step, liveness, the extra tiers and the human rate", () => {
  const { ladder } = decisionsFromHealth(health);
  assert.equal(ladder.window, "24 h");
  assert.deepEqual(ladder.counts, { rules: 300, model: 20, dispatcher: 40, supervisor: 5, human: 2, liveness: 1 });
  assert.equal(ladder.total, 368);
  assert.deepEqual(ladder.extra, [["owner_gate", 4]]);
  assert.deepEqual([ladder.humanPerAgentHour, ladder.agentHours, ladder.failuresPerHour], [0.05, 40, 3]);
  // Wave 3: tool calls per hour was never answered by the page's own window
  // (/api/scorecard/fleet): the dead field is gone.
  assert.ok(!("toolCallsPerHour" in ladder));
  assert.equal(decisionsFromHealth({ ...health, ladder_24h: {} }).ladder.counts.human, 0, "a step the server leaves out counts 0");
});

test("the page's window: interventions by kind only, no figure the scope cards or ladder already say (wave 3)", () => {
  const window = decisionsFromApi({
    window: "7d",
    ladder: { rules: 10, supervisor: 2, human: 3, liveness: 1 },
    landed_per_day: 4.5,
    escalations: 2,
    interventions: { total: 3, by_kind: { command: 2, resume: 1 } },
  });
  assert.equal(window.ladder.window, "7 d");
  assert.equal(window.ladder.counts.liveness, 1, "liveness restarts are counted, and the page names them in the legend");
  assert.deepEqual(window.interventionsByKind, { command: 2, resume: 1 });
  assert.equal(window.ladder.failuresPerHour, null);
  for (const gone of ["landedPerDay", "escalations", "interventions"]) assert.ok(!(gone in window), gone);
});

test("the scorecard's ladder legend names liveness beside the five steps", () => {
  const view = readFileSync(new URL("../src/components/scorecard/FleetDecisions.tsx", import.meta.url), "utf8");
  assert.match(view, /data-ladder-liveness/);
  assert.doesNotMatch(view, /tool calls\/h/);
});

test("idle hours by mission: owner work is said, never flagged idle, and keeps its hours", () => {
  const answer = {
    missions: [
      { mission: 1, text: "backlog", hours: 24, idle_hours: 24, idle: true, owner_work: false },
      { mission: 2, text: "owner", hours: 24, idle_hours: 20, idle: false, owner_work: true },
      { mission: 3, text: "busy", hours: 24, idle_hours: 0, idle: false, owner_work: false },
      { mission: 4, text: "older server", hours: 24, idle_hours: 20, idle: true, owner_work: true },
      { mission: 5, text: "no field", hours: 24, idle_hours: 20, idle: true },
    ],
  };
  const rows = decisionsFromApi(answer).idleHoursByMission ?? [];
  assert.deepEqual(
    rows.map((row) => [row.mission, row.idle, row.ownerWork, row.idleHours]),
    [
      [1, true, false, 24],
      [2, false, true, 20],
      [3, false, false, 0],
      [4, false, true, 20],
      [5, true, false, 20],
    ],
  );
});

test("idle hours by mission: paused hours are read, 0 from an older server (objective 099)", () => {
  const answer = {
    missions: [
      { mission: 6, text: "paused", hours: 24, idle_hours: 4, paused_hours: 20, idle: false, owner_work: false },
      { mission: 7, text: "older server", hours: 24, idle_hours: 24, idle: true, owner_work: false },
    ],
  };
  const rows = decisionsFromApi(answer).idleHoursByMission ?? [];
  assert.deepEqual(
    rows.map((row) => [row.mission, row.idle, row.idleHours, row.pausedHours]),
    [
      [6, false, 4, 20],
      [7, true, 24, 0],
    ],
  );
});

test("snapshotFreshness detects fresh, aging (>=3m), frozen (>=10m), and node-heartbeat drift (#63)", () => {
  const MIN = 60_000;
  const NOW = 20_000 * MIN;

  assert.equal(snapshotFreshness(NOW - 2 * MIN, NOW, NOW - 2 * MIN).level, "fresh");
  assert.equal(snapshotFreshness(NOW - 3 * MIN, NOW, NOW - 3 * MIN).level, "aging");
  assert.equal(snapshotFreshness(NOW - 10 * MIN, NOW, NOW - 10 * MIN).level, "frozen");
  // Snapshot only 1m old, but a worker node heartbeat is 4m newer (>=3m drift) -> frozen.
  assert.equal(snapshotFreshness(NOW - 4 * MIN, NOW, NOW).level, "frozen");
});

test("fleet.ts normalizes top-level generated_at_ms with health fallback", () => {
  const fleetSrc = readFileSync(new URL("../src/fleet.ts", import.meta.url), "utf8");
  assert.ok(fleetSrc.includes("generated_at_ms: optionalNumber(raw.generated_at_ms) ?? health.generated_at_ms") || fleetSrc.includes("const generated_at_ms = optionalNumber(raw.generated_at_ms) ?? health.generated_at_ms;"));
});

test("an agent is watched only when the server says so of a live execution", () => {
  // Round 3 of #352: the one fact that opens keys and input and counts it
  // up; the browser grades nothing of its own (no liveness_state, no
  // silence_ms). fleet.ts has runtime imports, so its source is read.
  const fleetSrc = readFileSync(new URL("../src/fleet.ts", import.meta.url), "utf8");
  assert.ok(fleetSrc.includes("watched: raw.live === true && raw.watched === true,"));
  assert.doesNotMatch(fleetSrc, /liveness_state|silence_ms|AgentLivenessState/);
  const ordering = readFileSync(new URL("../src/ordering.ts", import.meta.url), "utf8");
  assert.doesNotMatch(ordering, /agentLiveness|WorkingGrade|agentQuietMs|agentStalledMs/);
});

test("liveScreen: the pane when readable, the judged screen marked as such when not, else a short note", () => {
  const pane = (live: boolean, text = "") => ({ live, terminal: "t1", session_id: "s", captured_at_ms: 1, text });
  const judged = { text: "kept screen", at: 42 };
  assert.deepEqual(liveScreen(null, judged), { kind: "connecting" });
  assert.deepEqual(liveScreen(pane(true, "now"), judged), { kind: "live", text: "now" });
  assert.deepEqual(liveScreen(pane(true, ""), { text: null, at: null }), { kind: "live", text: "" });
  assert.deepEqual(liveScreen(pane(false), judged), { kind: "snapshot", text: "kept screen", at: 42 });
  assert.deepEqual(liveScreen(pane(false), { text: "  \n", at: 42 }), { kind: "elsewhere" });
  assert.deepEqual(liveScreen(pane(false), { text: null, at: null }), { kind: "elsewhere" });
});

test("paneIntervalMs: 3 s while the pane is readable and the agent runs, 30 s otherwise", () => {
  const pane = (live: boolean) => ({ live, terminal: null, session_id: null, captured_at_ms: 0, text: "" });
  assert.equal(paneIntervalMs(null, true), 3_000);
  assert.equal(paneIntervalMs(pane(true), true), 3_000);
  assert.equal(paneIntervalMs(pane(false), true), 30_000);
  assert.equal(paneIntervalMs(pane(true), false), 30_000);
  assert.equal(paneIntervalMs(null, false), 30_000);
});
