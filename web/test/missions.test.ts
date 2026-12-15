// Missions, timeline, activity, checkpoints, recovery, episodes, policy, and shift-guard contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import * as M from "../src/missions.ts";
import * as TL from "../src/missionTimeline.ts";
import * as ACT from "../src/taskActivity.ts";
import * as CP from "../src/taskCheckpoints.ts";
import * as REC from "../src/taskRecovery.ts";
import * as EP from "../src/episodes.ts";
import * as PP from "../src/projectPolicy.ts";
import * as SG from "../src/shiftGuard.ts";
import * as TR from "../src/taskRemote.ts";

test("missions vocabulary and command/label builders", () => {
  assert.ok(M.TASK_STATES.length >= 8);
  assert.equal(M.approveCommand("n1"), "spawn resident approve --name n1");
  assert.ok(M.stageStep({ stage: "running" } as never).label.length > 0);
  assert.equal(M.formatTaskGrading({} as never), null);
  assert.ok(M.taskReviewCommands(42, "en").length >= 1);
  assert.deepEqual(M.taskReviewCommands(null, "en"), []);
  assert.equal(M.isReviewable({ state: "done", candidate: "x" } as never), true);
  assert.equal(M.isReviewable({ state: "running", candidate: null } as never), false);
  assert.equal(M.normalizeHalt(null), null);
  assert.equal(M.normalizePause(null), null);
  assert.equal(M.normalizeMissions(null)?.missions?.length ?? 0, 0);
  assert.equal(M.normalizeTaskTexts(null).brief, null);
});

test("timeline empty-state guards, filters and labels", () => {
  assert.equal(TL.isLive({ lanes: [] }), false);
  assert.equal(TL.hasBars({ lanes: [] }), false);
  assert.ok(Object.keys(TL.PHASE_LABEL).length >= 1);
  const emptyTl = TL.deriveMissionTimeline([], 100_000);
  assert.deepEqual(emptyTl.lanes, []);
  assert.deepEqual(TL.filterLanes([], null, "all"), []);
  const seg = { phase: "running", start: 100, end: 200 };
  assert.equal(TL.phaseAt({ segments: [seg] } as never, 150, 300), seg);
  assert.equal(TL.phaseAt({ segments: [seg] } as never, 50, 300), null);
  assert.ok(TL.taskAgent({ agent_id: "agent_worker_1", kind: "worker" }, "en").length > 0);
  const midnight = new Date(2026, 0, 1, 0, 0).getTime();
  assert.equal(TL.earlierLabel(3, midnight, midnight + 1000, "en"), "3 tasks ended before 00:00");
  assert.equal(TL.LANE_DAY_MS, 86_400_000);
});

test("task activity liveness words", () => {
  assert.equal(ACT.QUIET_MS, 600_000);
  assert.equal(ACT.STALLED_MS, 1_200_000);
  assert.equal(ACT.spanWords(60_000), "1m");
  assert.equal(ACT.spanWords(3_600_000), "1h 0m");
  assert.equal(ACT.normalizeActivity(null), null);
  const line = ACT.activityLine({ current_tool: "cargo", last_event_at_ms: 1000 } as never, 2000, "en");
  assert.ok(line !== null);
  const live = ACT.taskLiveness({ state: "delivered", last_event_at_ms: 1000 } as never, 2000);
  assert.ok(ACT.livenessLabel(live, "en").length > 0);
});

test("checkpoints url/digest/risk labels", () => {
  assert.equal(CP.taskCheckpointsUrl(42), "/api/tasks/42/checkpoints");
  assert.equal(CP.shortDigest("abcdef1234567890"), "abcdef1234");
  assert.equal(CP.normalizeTaskSync(null), null);
  assert.deepEqual(CP.normalizeTaskCheckpointView(null).checkpoints, []);
  assert.ok(CP.unsyncedRiskTone("high").length > 0);
  assert.ok(CP.unsyncedRiskLabel("high", "en").length > 0);
});

test("recovery handlers and labels", () => {
  assert.equal(REC.normalizeHandlerKind(null), null);
  assert.equal(REC.normalizeTaskRecovery(null), null);
  assert.ok(REC.handlerDisplay({ kind: "worker", node: "n1", engine: "codex", model: "gpt-5" }, "en", 1000).label.length > 0);
  for (const tone of ["ok", "info", "wait", "fail"] as const) {
    assert.ok(REC.recoveryToneClass(tone).length > 0);
  }
  assert.ok(REC.attemptOutcomeLabel("rate_limited", "en").length > 0);
});

test("episodes vocabulary/url/filter/stats", () => {
  assert.ok(EP.EPISODE_OUTCOMES.length >= 1);
  assert.equal(EP.episodesUrl(3), "/api/episodes?mission=3");
  assert.deepEqual(EP.filterEpisodes([], {}), []);
  assert.deepEqual(EP.episodeSyncPoints({ review_sync_points: [], gate_verdicts: [] } as never), []);
  assert.deepEqual(EP.availableMissionIds([]), []);
  assert.equal(EP.outcomeTone("landed"), "success");
  assert.equal(EP.episodeStatsByPreset([]).size, 0);
});

test("project policy dispatch gating", () => {
  assert.equal(PP.canDispatchNewChat({ kind: "operator" } as never), true);
  assert.equal(PP.canDispatchNewChat({ kind: "viewer" } as never), false);
  assert.ok(PP.deriveProjectPolicy(null, null) !== null);
  assert.ok(PP.acceptPolicyLabel("gate", "en").length > 0);
  const req = PP.composeNewChatDispatch("fix bug", { kind: "operator" } as never);
  assert.ok(req !== null);
});

test("shift guard constants and task remote status helpers", () => {
  assert.equal(SG.MOVED_ROW_PRESS_DELAY_MS, 500);
  assert.equal(SG.OWN_INPUT_WINDOW_MS, 500);
  const doc = { addEventListener: () => {}, removeEventListener: () => {} };
  const el = { ownerDocument: doc, children: [] } as never;
  const guard = SG.createShiftGuard(el);
  guard.dispose();
  assert.equal(TR.taskRemoteLine(null, 1000, "en"), null);
});
