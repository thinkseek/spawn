// Missions, timeline, activity, checkpoints, recovery, episodes, policy, and shift-guard contracts.
import assert from "node:assert/strict";
import { existsSync, readdirSync, readFileSync, realpathSync, statSync } from "node:fs";
import { join, resolve } from "node:path";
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
import { focusedMission, missionOwnerOfTask, projectsNewRequestMissionId } from "../src/ordering.ts";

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

test("timeline, automation and causal lookups ignore Object.prototype keys", async () => {
  const [AUTO, CT] = await Promise.all([import("../src/automations.ts"), import("../src/causalTrace.ts")]);
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    assert.equal(TL.verdictColor(key), "var(--muted-foreground)"); assert.equal(CT.verdictTone(key), "muted");
    const staged = TL.taskBar({ id: 1, state: "running", created_at_ms: 0, updated_at_ms: 2, revisions: 0, stages: [{ stage: key, at_ms: 1, verdict: null }], review_note: null, last_gate: null } as never, { gate: { kind: "open" } as never, accept: "gate", halted: false } as never); assert.equal(staged?.outcome, "open");
    const legacy = TL.taskBar({ id: 2, state: key, created_at_ms: 0, updated_at_ms: 5, revisions: 0, stages: [], review_note: null, last_gate: null } as never, { gate: null, accept: "gate", halted: false } as never); assert.equal(legacy?.segments[0].phase, "working");
    const trigger = AUTO.describeTrigger({ kind: "schedule", cron: "* * * * *", timezone: "UTC", misfire: { kind: key } } as never, "zh"); assert.ok(trigger.includes(key) && !trigger.includes("function"));
  }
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

function repoRoot(): string {
  const local = fileURLToPath(new URL("../..", import.meta.url));
  if (existsSync(join(local, "docs"))) return local;
  try {
    const nm = realpathSync(fileURLToPath(new URL("../node_modules", import.meta.url)));
    const controller = resolve(nm, "../..");
    if (existsSync(join(controller, "docs"))) return controller;
  } catch {
    // Fall through to the local tree so the walk fails loudly.
  }
  return local;
}

test("zero suspected-stuck wording anywhere in web/src or docs", () => {
  const root = repoRoot();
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
  miniFire(container.find("revise open", (el) => el.tagName === "BUTTON" && el.textContent?.includes("Request changes")), "click");
  await miniSettle();
  const reviseInput = container.find("revise input", (el) => el.tagName === "INPUT");
  reviseInput.value = "Fix A";
  miniFire(reviseInput, "input", { target: reviseInput });
  await miniSettle();
  miniFire(container.find("accept button", (el) => el.getAttribute("data-testid") === "task-accept-master"), "click");
  await miniSettle();
  assert.ok(resolveMaster);
  render(2); await miniSettle();
  assert.ok(container.textContent.includes("Task 2"));
  assert.equal(container.querySelector('[placeholder="Describe what needs to be changed…"]'), null, "revise form resets on task switch");
  miniFire(container.find("revise open 2", (el) => el.tagName === "BUTTON" && el.textContent?.includes("Request changes")), "click");
  await miniSettle();
  assert.equal(container.find("revise input", (el) => el.tagName === "INPUT").value, "", "revise reason resets on task switch");
  const accept2 = container.find("accept button", (el) => el.getAttribute("data-testid") === "task-accept-master");
  assert.equal(accept2.hasAttribute("disabled"), false);
  assert.equal(accept2.textContent?.includes("Sending"), false);
  resolveMaster!(Response.json({ command_id: 5 }, { status: 202 }));
  await miniSettle();
  assert.equal(container.textContent.includes("Sent acceptance decision to Master."), false);
});


test("TaskCheckpoints resets pending action feedback when taskId changes", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement: h }, { createRoot }, { TaskCheckpoints }, { ensureAppStoreBridge }, { setLocale }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/missions/TaskCheckpoints.tsx"), import("../src/appStore.ts"), import("../src/i18n.ts"),
  ]);
  ensureAppStoreBridge();
  setLocale("en");
  const view = (taskId: number) => ({
    task_id: taskId, mission_id: 7, task_state: "reported", active_job: null,
    sync: { last_sync_at_ms: 1, checkpoint_count: 1, unsynced_risk: "none", unsynced_reason: "", sync_age_ms: 1, recoverable_scope: { kind: "none" }, confirmed_only_guarantee: true },
    checkpoints: [{ job_id: "job-1", lease_epoch: 1, turn_seq: 1, node_id: "n1", snapshot_digest: `sha256:${"a".repeat(64)}`, tree_digest: `sha256:${"b".repeat(64)}`, reason: "turn_end", summary: null, delta_bytes: null, recorded_at_ms: 1700000000000, snapshot_live: true }],
  });
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/checkpoints/action")) return new Promise<Response>(() => {});
    if (url.includes("/api/tasks/2/checkpoints")) return Response.json(view(2));
    if (url.includes("/api/tasks/1/checkpoints")) return Response.json(view(1));
    return Response.json({});
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());
  root.render(h(TaskCheckpoints, { taskId: 1, settled: false }));
  await miniSettle(); await miniSettle();
  const forkButton = () => container.find("fork button", (el) => el.tagName === "BUTTON" && el.textContent?.trim() === "Fork");
  miniFire(forkButton(), "click");
  await miniSettle();
  assert.equal(forkButton().hasAttribute("disabled"), true);
  root.render(h(TaskCheckpoints, { taskId: 2, settled: false }));
  await miniSettle(); await miniSettle();
  assert.ok(container.textContent?.includes("job") || container.textContent?.includes("Fork"));
  const fork2 = forkButton();
  assert.equal(fork2.hasAttribute("disabled"), false);
  assert.equal(fork2.getAttribute("data-loading"), null);
});


test("AutomationsView clears stale busy state when switching actions", async (t) => {
  const { installMiniDom, MiniElement, miniFire, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement: h }, { createRoot }, { AutomationsView }, { ensureAppStoreBridge }, { setLocale }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/automations/AutomationsView.tsx"), import("../src/appStore.ts"), import("../src/i18n.ts"),
  ]);
  ensureAppStoreBridge();
  setLocale("en");
  const board = {
    automations: [{
      id: 1, mission_id: 7, project_boundary: "m", name: "Nightly", brief: "b",
      trigger_spec: { kind: "schedule", cron: "0 * * * *", timezone: "UTC", misfire: { kind: "skip" } },
      timezone: "UTC", misfire_policy: { kind: "skip" }, delivery_target: { kind: "mission_report", location: "r" },
      paid_auth: { kind: "subscription_only" }, outbound_auth: { kind: "draft_only" }, state: { kind: "active" },
      generation: 1, auth_epoch: 1, rounds_completed: 0, spent_usd_micros: 0, next_due_ms: null,
    }],
    timeline: [{
      run_id: 10, automation_id: 1, automation_name: "Nightly", mission_id: 7, task_id: null,
      trigger_kind: "schedule", dedup_key: "slot", slot_label: null, status: "completed",
      cost_usd_micros: 0, billing: "subscription", deliverable_ref: null,
      outbound_state: { kind: "sending", idempotency_key: "k", channel: "c", recipient: "r", draft_ref: "d", attempted_at_ms: 5, verify_attempts: 1 },
      decision_needed: null, started_at_ms: 1, finished_at_ms: 2,
    }],
    summary: { total_runs: 0, completed_runs: 0, blocked_runs: 0, cancelled_runs: 0, total_cost_usd_micros: 0, paid_cost_usd_micros: 0, deliverables: [], decisions_needed: [{ automation_id: 1, run_id: 9, category: "draft_awaiting_publish", summary: "Draft ready", at_ms: 1 }] },
  };
  let acts = 0;
  t.mock.method(globalThis, "fetch", async (input: string | URL | Request, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input instanceof URL ? input.toString() : input.url;
    if (url.includes("/api/automations/act")) {
      acts += 1;
      if (acts === 1) return new Promise<Response>((_resolve, reject) => {
        init?.signal?.addEventListener("abort", () => reject(new DOMException("The operation was aborted.", "AbortError")));
      });
      return Response.json({ ok: true });
    }
    if (url.includes("/api/automations")) return Response.json(board);
    if (url.includes("/api/home")) return Response.json({});
    return Response.json({});
  });
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => root.unmount());
  root.render(h(AutomationsView, { canMutate: true }));
  await miniSettle(); await miniSettle();
  const approve = () => container.find("approve button", (el) => el.getAttribute("data-testid") === "approve-publish-9");
  const pause = () => container.find("pause button", (el) => el.tagName === "BUTTON" && el.textContent?.trim() === "Pause");
  miniFire(approve(), "click");
  await miniSettle();
  assert.equal(approve().textContent?.trim(), "Approving…");
  miniFire(pause(), "click");
  await miniSettle(); await miniSettle(); await miniSettle();
  assert.equal(acts, 2);
  assert.equal(approve().textContent?.trim(), "Approve publish");
  assert.equal(approve().hasAttribute("disabled"), false);
  assert.equal(pause().hasAttribute("disabled"), false);
  assert.ok(container.textContent?.includes("sending"), "persisted sending outbound state renders its own label");
});

test("focusedMission and missionOwnerOfTask align auto-focus with new request target", () => {
  const closed = { id: 10, state: "closed", halted: null, gate: null, tasks: [], created_at_ms: 10, updated_at_ms: 10 } as never;
  const open4 = { id: 4, state: "open", halted: null, gate: null, tasks: [{ id: 401 }], created_at_ms: 4, updated_at_ms: 4 } as never;
  const open5 = { id: 5, state: "open", halted: null, gate: null, tasks: [], created_at_ms: 5, updated_at_ms: 5 } as never;

  assert.equal(focusedMission([closed, open4], null)?.id, 4);
  assert.equal(focusedMission([closed, open4], 10)?.id, 10);
  assert.equal(focusedMission([closed, open4, open5], null), null);
  assert.equal(missionOwnerOfTask([closed, open4, open5], 401), 4);
  assert.equal(missionOwnerOfTask([closed, open4, open5], 999), null);
  assert.equal(missionOwnerOfTask([closed, open4, open5], null), null);

  assert.equal(
    projectsNewRequestMissionId("missions", [closed, open4], { missionId: null, taskId: null }, 10),
    4,
  );
  assert.equal(
    projectsNewRequestMissionId("missions", [closed, open4, open5], { missionId: null, taskId: null }, 10),
    null,
  );
  assert.equal(
    projectsNewRequestMissionId("missions", [closed, open4, open5], { missionId: 10, taskId: null }, 4),
    10,
  );
  assert.equal(
    projectsNewRequestMissionId("missions", [closed, open4, open5], { missionId: null, taskId: 401 }, 10),
    4,
  );
  assert.equal(
    projectsNewRequestMissionId("features", [closed, open4, open5], { missionId: null, taskId: null }, 10),
    10,
  );
});

test("NewChatDialog preserves explicit initialMissionId across empty-to-loaded missions transition", async (t) => {
  const { installMiniDom, MiniElement, miniSettle } = await import("./harness/miniDom.ts");
  const win = installMiniDom();
  for (const name of ["HTMLElement", "Element", "Node"]) Object.defineProperty(globalThis, name, { value: MiniElement, configurable: true, writable: true });
  Object.assign(MiniElement.prototype, { getBoundingClientRect: () => ({ width: 800, height: 600, top: 0, left: 0, right: 800, bottom: 600 }), scrollIntoView: () => {}, focus: () => {} });
  Object.assign(win, { matchMedia: () => ({ matches: false, addEventListener() {}, removeEventListener() {} }) });
  if (typeof globalThis.ResizeObserver === "undefined") Object.defineProperty(globalThis, "ResizeObserver", { configurable: true, value: class { observe() {} disconnect() {} } });
  const [{ createElement: h }, { createRoot }, { NewChatDialog }, { setLocale }] = await Promise.all([
    import("react"), import("react-dom/client"), import("../src/components/NewChatDialog.tsx"), import("../src/i18n.ts"),
  ]);
  setLocale("zh");
  const container = win.document.body.appendChild(win.document.createElement("div"));
  const root = createRoot(container as never);
  t.after(() => { root.unmount(); setLocale("en"); });

  root.render(h(NewChatDialog, { missions: [], initialMissionId: 4, catalog: null, role: { kind: "operator" }, onClose: () => {} }));
  await miniSettle();
  const closed10 = { id: 10, state: "closed", text: "Closed Ten", halted: null, gate: null, tasks: [], created_at_ms: 10, updated_at_ms: 10 } as never;
  const open4 = { id: 4, state: "open", text: "Open Four", halted: null, gate: null, tasks: [], created_at_ms: 4, updated_at_ms: 4 } as never;
  root.render(h(NewChatDialog, { missions: [closed10, open4], initialMissionId: 4, catalog: null, role: { kind: "operator" }, onClose: () => {} }));
  await miniSettle();

  const select = container.find("project select", (el) => el.getAttribute("id") === "new-chat-project");
  assert.equal(select.options.find((o) => o.selected)?.getAttribute("value"), "4");
  assert.ok(container.textContent?.includes("Open Four"));
});
