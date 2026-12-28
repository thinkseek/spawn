// Missions, timeline, activity, checkpoints, recovery, episodes, policy, and shift-guard contracts.
import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import "./harness/tsxLoader.ts";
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
  assert.equal(ACT.spanWords(60_000), "1m");
  assert.equal(ACT.spanWords(3_600_000), "1h 0m");
  assert.equal(ACT.normalizeActivity(null), null);
  assert.equal(ACT.normalizeTaskLivenessState("stalled"), null);
  const line = ACT.activityLine({ current_tool: "cargo", last_event_at_ms: 1000 } as never, 2000, "en");
  assert.ok(line !== null);
  const quietLong = ACT.taskLiveness({ state: "delivered", last_event_at_ms: 1000 } as never, false, 1000 + 25 * 60_000);
  assert.equal(quietLong.state, "briefed_quiet");
  assert.equal(ACT.livenessLabel(quietLong, "zh"), "静默运行");
  assert.equal(ACT.livenessLabel(quietLong, "en"), "Quiet");
});

test("zero suspected-stuck wording anywhere in web/src or docs", () => {
  const root = fileURLToPath(new URL("../..", import.meta.url));
  const forbidden = [/疑似/, /An agent looks stuck/, /Possibly stalled/, /Stalled\?/];
  const walk = (dir: string, out: string[] = []): string[] => {
    for (const name of readdirSync(dir)) {
      const full = join(dir, name);
      const st = statSync(full);
      if (st.isDirectory()) walk(full, out);
      else if (/\.(ts|tsx|md)$/.test(name)) out.push(full);
    }
    return out;
  };
  const hits: string[] = [];
  for (const file of [...walk(join(root, "web/src")), ...walk(join(root, "docs"))]) {
    const body = readFileSync(file, "utf8");
    for (const pat of forbidden) {
      if (pat.test(body)) hits.push(`${file.slice(root.length)}: matched ${pat}`);
    }
  }
  assert.deepEqual(hits, []);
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

test("TaskPanel drops late verification responses after switching tasks", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement: h }, { createRoot }, { TaskPanel }, { setLocale }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/missions/TaskPanel.tsx"), import("../src/i18n.ts"),
  ]);
  setLocale("en");
  let resolveMaster: ((r: Response) => void) | null = null;
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/api/master/message")) return new Promise<Response>((resolve) => { resolveMaster = resolve; });
    if (url.includes("/api/deliverables")) return Response.json({ items: [] });
    return Response.json({ task_id: 1, mission_id: 7, task_state: "accepted", sync: null, checkpoints: [] });
  });
  const mission = { id: 7, text: "M", state: "active", gate: null, tasks: [] } as never;
  const lane = { key: "lane", mission, name: "Mission", state: "active", halted: null, counts: {}, bars: [], lastActivity: 1 } as never;
  const bar = (id: number) => ({
    key: `task:${id}`, label: `Task ${id}`, start: 1, end: 2, segments: [], verdicts: [], returns: [], outcome: "open", attempts: 1, stalled: false,
    task: { id, kind: "resident", agent_id: "a", session_id: "s", brief: "Do it", brief_bytes: null, state: "accepted", raw_state: "accepted", candidate: null, objective: null, metric: null, report: null, report_bytes: null, review_note: null, review_note_bytes: null, created_at_ms: 1, updated_at_ms: 2, model: "default", stages: [], activity: null, remote: null, recovery: null, last_gate: null, sync: null, label: `Task ${id}` },
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());
  const render = (id: number) => root.render(h(TaskPanel, { bar: bar(id), lane, now: 2, guards: null, reduceMotion: true, onClose: () => {}, onZoom: () => {} }));
  render(1); await miniSettle();
  miniFire(container.find("accept button", (el) => el.getAttribute("data-testid") === "task-accept-master"), "click");
  await miniSettle();
  assert.ok(resolveMaster);
  render(2); await miniSettle();
  assert.ok(container.textContent.includes("Task 2"));
  resolveMaster!(Response.json({ command_id: 5 }, { status: 202 }));
  await miniSettle();
  assert.equal(container.textContent.includes("Sent acceptance decision to Master."), false);
});
