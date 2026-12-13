// Static-markup render smoke for Wave 5 Track 5B:
//   - #472: real react-dom/server coverage of TraceView, MissionTimeline,
//     SessionStreamView (empty/rich/long-turn cap) and the ResourceStore
//     backed GateChecks loading state;
//   - #384: the four Causal Status badges in zh/en, the CausalChain strip +
//     inspector (bounded excerpt, expand label, gate-log/session-trace jumps)
//     and the keyboard-first Triage components integrated into ActionRequired
//     (badge, hint, toggle, exact CLI command arm bars, empty/error states).
//
// Run: `node --test test/webRenderSmoke.test.ts` (or the bare `node --test`
// gate). The file itself contains no JSX (Node strips types but knows no
// JSX): components are built with React.createElement, and
// harness/tsxLoader.ts makes the src `.tsx` graph loadable. Zero new dependencies: react-dom/server ships with
// the existing react-dom.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

// The production React build before any react import (the dynamic imports
// below are the first ones).
process.env.NODE_ENV = "production";

// ---------------------------------------------------------------------------
// Minimal browser globals. renderToStaticMarkup never runs effects/layout
// effects, but a few render-phase initializers read storage/media (e.g.
// useStoredChoice's localStorage seed) and module scope builds the live
// singleton with window/navigator guards. A tiny in-memory shim keeps every
// render path deterministic and free of real browser state.
// ---------------------------------------------------------------------------

function installBrowserShim(): void {
  const storage = new Map<string, string>();
  const localStorageShim = {
    getItem(key: string): string | null {
      return storage.has(key) ? (storage.get(key) as string) : null;
    },
    setItem(key: string, value: string): void {
      storage.set(key, String(value));
    },
    removeItem(key: string): void {
      storage.delete(key);
    },
    clear(): void {
      storage.clear();
    },
    key(index: number): string | null {
      return Array.from(storage.keys())[index] ?? null;
    },
    get length(): number {
      return storage.size;
    },
  };
  const matchMediaShim = (query: string) => ({
    matches: false,
    media: query,
    onchange: null,
    addListener(): void {},
    removeListener(): void {},
    addEventListener(): void {},
    removeEventListener(): void {},
    dispatchEvent(): boolean {
      return false;
    },
  });
  const noop = (): void => {};
  const windowShim = {
    localStorage: localStorageShim,
    sessionStorage: localStorageShim,
    matchMedia: matchMediaShim,
    addEventListener: noop,
    removeEventListener: noop,
    dispatchEvent: () => false,
    location: {
      href: "http://smoke.test/",
      origin: "http://smoke.test",
      protocol: "http:",
      host: "smoke.test",
      hostname: "smoke.test",
      port: "",
      pathname: "/",
      search: "",
      hash: "",
    },
    history: { replaceState: noop, pushState: noop },
    requestAnimationFrame: (callback: (time: number) => void): ReturnType<typeof setTimeout> =>
      setTimeout(() => callback(performance.now()), 0),
    cancelAnimationFrame: (id: ReturnType<typeof setTimeout>): void => clearTimeout(id),
    setTimeout,
    clearTimeout,
    setInterval,
    clearInterval,
    innerWidth: 1280,
    innerHeight: 800,
    devicePixelRatio: 1,
  };
  Object.defineProperty(globalThis, "window", { value: windowShim, configurable: true, writable: true });
  Object.defineProperty(globalThis, "localStorage", { value: localStorageShim, configurable: true, writable: true });
  Object.defineProperty(globalThis, "sessionStorage", { value: localStorageShim, configurable: true, writable: true });
  Object.defineProperty(globalThis, "matchMedia", { value: matchMediaShim, configurable: true, writable: true });
}

installBrowserShim();

const ReactNamespace = await import("react");
const React = (ReactNamespace as { default?: typeof ReactNamespace }).default ?? ReactNamespace;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { CausalStatusBadge, CausalChain } = await import("../src/components/causal/CausalChain.tsx");
const { ActionRequired } = await import("../src/components/home/ActionRequired.tsx");
const { TriageArmBar, TriagePreview } = await import("../src/components/home/TriagePanel.tsx");
const { TraceView } = await import("../src/components/trace/TraceView.tsx");
const { MissionTimeline } = await import("../src/components/missions/MissionTimeline.tsx");
const { SessionStreamView } = await import("../src/components/trace/SessionStreamView.tsx");
const { GateChecks } = await import("../src/components/missions/TaskGate.tsx");
const { TerminalPanel } = await import("../src/components/Terminal.tsx");
const { AgentDetail } = await import("../src/components/fleet/AgentDetail.tsx");
const { MasterDrawer } = await import("../src/components/MasterDrawer.tsx");
const { AutomationView } = await import("../src/components/automation/AutomationView.tsx");
const { SettingsView } = await import("../src/components/settings/SettingsView.tsx");
const { NewChatDialog, ProjectContextBar } = await import("../src/components/WorkspaceChrome.tsx");
const { chainFromAlertAction, chainFromTaskDetail } = await import("../src/causalTrace.ts");
const { CAUSAL_STATUS_WORDS } = await import("../src/causalTrace.ts");

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type AnyProps = Record<string, any>;
function h(type: unknown, props: AnyProps | null = null, ...children: unknown[]): unknown {
  return React.createElement(type as never, props as never, ...(children as never[]));
}
function render(element: unknown): string {
  return renderToStaticMarkup(element as Parameters<typeof renderToStaticMarkup>[0]);
}
const setZh = (): void => i18n.setLocale("zh");
const setEn = (): void => i18n.setLocale("en");
const noop = (): void => {};

// ---------------------------------------------------------------------------
// Fixtures (shapes mirror web/test/causalTrace.test.ts, sessionStream.test.ts
// and missionTimeline.test.ts).
// ---------------------------------------------------------------------------

const T0 = 1_700_000_000_000;
const SHA40 = "abcdef1234567890abcdef1234567890abcdef12";
const BASE40 = "0123456789abcdef0123456789abcdef01234567";

function gateFixture(overrides: AnyProps = {}): AnyProps {
  return {
    verdict: "rejected",
    reason: null,
    metric: null,
    candidate: null,
    at_ms: 1_000,
    log: null,
    ...overrides,
  };
}

function taskDetailFixture(overrides: AnyProps = {}): AnyProps {
  return {
    id: 42,
    mission_id: 7,
    kind: "objective",
    agent_id: "agent_w1",
    session_id: "session_worker_w1_7",
    state: "accepted",
    revisions: 3,
    objective: 11,
    candidate: SHA40,
    base: BASE40,
    metric: "tests",
    scenario: "nightly-e2e",
    brief: "brief",
    review_note: null,
    created_by: "integrator",
    created_at_ms: T0,
    delivered_at_ms: T0 + 1_000,
    updated_at_ms: T0 + 2_000,
    report: "## Report\n\nAll checks ran.",
    gate_log: null,
    gates: [gateFixture({ at_ms: T0 + 1_000, reason: "first red", log: "round 1 failure" })],
    ...overrides,
  };
}

function alertItemFixture(overrides: AnyProps = {}): AnyProps {
  return {
    key: "alert:command_failed:123",
    tone: "act",
    since_ms: T0,
    session_id: "session_worker_w1_7",
    agent_id: "agent_w1",
    subject: {
      kind: "alert",
      alert_key: "command_failed:123",
      alert_kind: "command_failed",
      subject: "worker command failed",
      text: "command `cargo test` exited 1",
    },
    capability: { kind: "read_only", command: "spawn alert judge command_failed:123 right" },
    attention: { kind: "active" },
    ...overrides,
  };
}

function nonAlertItemFixture(): AnyProps {
  return {
    key: "q:1",
    tone: "act",
    since_ms: T0,
    session_id: "session_worker_w1_7",
    agent_id: "agent_w1",
    subject: { kind: "supervisor_question", text: "Which provider should we wire next?" },
    capability: { kind: "info_only" },
    attention: { kind: "active" },
  };
}

function eventFixture(
  id: number,
  atMs: number,
  name: string,
  detail: unknown = {},
  executionId: string | null = "exec_1",
  source = "claude",
): AnyProps {
  return {
    event_id: id,
    session_seq: id,
    recorded_at_ms: atMs,
    source,
    execution_id: executionId,
    event_name: name,
    detail,
  };
}

/** The rich 13-event turn from sessionStream.test.ts (thinking, two reads,
 * edit, slow failed bash, commit, usage, stop) plus a coarse second turn. */
function richEvents(): AnyProps[] {
  const t0 = 1_794_224_000_000;
  return [
    eventFixture(1, t0 + 1_000, "message.received", { prompt: "Fix bug in Sidebar.tsx" }),
    eventFixture(2, t0 + 2_000, "agent.thinking", { thinking: "Inspect Sidebar drawer state first" }),
    eventFixture(3, t0 + 3_000, "tool.started", { tool_name: "Read", tool_use_id: "t_r1", summary: "web/src/components/Sidebar.tsx" }),
    eventFixture(4, t0 + 4_000, "tool.completed", { tool_use_id: "t_r1" }),
    eventFixture(5, t0 + 5_000, "tool.started", { tool_name: "Read", tool_use_id: "t_r2", summary: "web/src/components/Sidebar.tsx" }),
    eventFixture(6, t0 + 6_000, "tool.completed", { tool_use_id: "t_r2" }),
    eventFixture(7, t0 + 7_000, "tool.started", { tool_name: "Edit", tool_use_id: "t_e1", summary: "web/src/components/Sidebar.tsx" }),
    eventFixture(8, t0 + 8_000, "tool.completed", { tool_use_id: "t_e1" }),
    eventFixture(9, t0 + 9_000, "tool.started", { tool_name: "Bash", tool_use_id: "t_b1", summary: "node --test" }),
    eventFixture(10, t0 + 45_000, "tool.failed", { tool_use_id: "t_b1", error: "exit 1" }),
    eventFixture(11, t0 + 46_000, "artifact.committed", { branch: "feat/ui", commit: "abcdef1234567890", reason: "turn_stopped" }, "exec_1", "bridge"),
    eventFixture(12, t0 + 47_000, "model.usage", { input_tokens: 1200, output_tokens: 350, cache_read_tokens: 500 }),
    eventFixture(13, t0 + 48_000, "turn.stopped", { input_tokens: 100, output_tokens: 50 }),
    eventFixture(14, t0 + 60_000, "message.received", {}),
    eventFixture(15, t0 + 80_000, "turn.stopped", {}),
  ];
}

/** One turn with 45 Read steps: five over the SessionStreamView cap of 40. */
function longTurnEvents(): AnyProps[] {
  const events: AnyProps[] = [eventFixture(1, T0 + 1_000, "message.received", { prompt: "Long single turn" })];
  let id = 2;
  for (let i = 0; i < 45; i += 1) {
    events.push(
      eventFixture(id, T0 + 2_000 + i * 100, "tool.started", {
        tool_name: "Read",
        tool_use_id: `tr_${i}`,
        summary: `step-${i}.ts`,
      }),
    );
    id += 1;
    events.push(eventFixture(id, T0 + 2_050 + i * 100, "tool.completed", { tool_use_id: `tr_${i}` }));
    id += 1;
  }
  events.push(eventFixture(id, T0 + 60_000, "turn.stopped", {}));
  return events;
}

function missionTaskFixture(id: number, state: string, rows: Array<[string, number, string?]>): AnyProps {
  const list = rows.map(([stage, at, verdict], index) => ({
    stage,
    verdict: verdict ?? null,
    at_ms: T0 + at * 60_000,
    took_ms: index === 0 ? null : (at - rows[index - 1][1]) * 60_000,
  }));
  return {
    id,
    kind: "resident",
    agent_id: "agent_resident_supply",
    session_id: "session_resident_supply",
    brief: "Do the thing",
    state,
    raw_state: state,
    revisions: 0,
    review_note: null,
    report: null,
    candidate: null,
    objective: null,
    metric: null,
    last_gate: null,
    activity: null,
    stages: list,
    model: "default",
    created_by: "spawn-integrate",
    created_at_ms: list[0]?.at_ms ?? T0,
    updated_at_ms: list.at(-1)?.at_ms ?? T0,
  };
}

function missionFixture(id: number, tasks: AnyProps[]): AnyProps {
  return {
    id,
    text: "Supply PA: give every provider an AI business agent",
    origin: "human",
    sources: [],
    state: "active",
    summary: null,
    gate: "/gate/scenarios",
    accept: "gate",
    budget: null,
    baseline: null,
    halted: null,
    objectives: null,
    created_at_ms: T0,
    updated_at_ms: T0,
    tasks,
  };
}

const emptyCommands = new Map<string, unknown>();

// ---------------------------------------------------------------------------
// 1. Causal status badges: all four ADT states, both locales.
// ---------------------------------------------------------------------------

test("CausalStatusBadge renders every disposition token with bilingual words", () => {
  const statuses = ["owner_judged", "holding", "main_red", "flaky"] as const;
  for (const status of statuses) {
    setZh();
    const zhHtml = render(h(CausalStatusBadge, { status }));
    assert.match(zhHtml, new RegExp(`data-causal-status="${status}"`), `zh badge attr for ${status}`);
    assert.ok(zhHtml.includes(CAUSAL_STATUS_WORDS[status].zh), `zh word for ${status}: ${CAUSAL_STATUS_WORDS[status].zh}`);

    setEn();
    const enHtml = render(h(CausalStatusBadge, { status }));
    assert.match(enHtml, new RegExp(`data-causal-status="${status}"`), `en badge attr for ${status}`);
    assert.ok(enHtml.includes(CAUSAL_STATUS_WORDS[status].en), `en word for ${status}: ${CAUSAL_STATUS_WORDS[status].en}`);
  }
});

// ---------------------------------------------------------------------------
// 2. Full CausalChain from an alert action: four stages, badge, jumps.
// ---------------------------------------------------------------------------

test("CausalChain from an alert renders the four-stage strip and session jump in zh/en", () => {
  const item = alertItemFixture();
  const chain = chainFromAlertAction(item);
  assert.ok(chain, "alert fixture yields a chain");
  assert.equal(chain.status, "main_red");

  setZh();
  const zh = render(h(CausalChain, { chain }));
  assert.ok(zh.includes('data-causal-chain="alert:command_failed:123"'));
  assert.ok(zh.includes('data-causal-status="main_red"'));
  assert.ok(zh.includes("告警因果链"));
  for (const stage of ["commit", "checkpoint", "report_revision", "failing_scenario"]) {
    assert.ok(zh.includes(`data-causal-stage="${stage}"`), `strip stage ${stage}`);
  }
  assert.ok(zh.includes("提交"));
  assert.ok(zh.includes("检查点"));
  assert.ok(zh.includes("报告修订"));
  assert.ok(zh.includes("失败场景"));
  // The default inspector is the failing scenario: its alert-text excerpt and
  // the session-trace jump link are in the static markup.
  assert.ok(zh.includes("cargo test"));
  assert.ok(zh.includes('data-causal-jump="session-trace"'));
  assert.ok(zh.includes('href="#/sessions/session_worker_w1_7"'));
  assert.ok(zh.includes("打开会话 Trace"));

  setEn();
  const en = render(h(CausalChain, { chain }));
  assert.ok(en.includes("Alert causal chain"));
  assert.ok(en.includes("Main red"));
  assert.ok(en.includes("Commit"));
  assert.ok(en.includes("Checkpoint"));
  assert.ok(en.includes("Report revision"));
  assert.ok(en.includes("Failing scenario"));
  assert.ok(en.includes("Open session trace"));
  assert.ok(en.includes('href="#/sessions/session_worker_w1_7"'));
});

// ---------------------------------------------------------------------------
// 3. Task chain with a long gate log: bounded excerpt, expand control,
//    gate-log jump, and the full tail withheld from static markup.
// ---------------------------------------------------------------------------

test("CausalChain task inspector bounds a long excerpt and offers expand + gate jump", () => {
  const longLog = "L".repeat(1_200);
  const detail = taskDetailFixture({
    gates: [gateFixture({ at_ms: T0 + 1_000, reason: "first red", log: longLog })],
  });
  const chain = chainFromTaskDetail(detail);
  assert.equal(chain.id, "task:42");
  assert.equal(chain.status, "main_red");
  const scenarioNode = chain.nodes.find((node) => node.stage === "failing_scenario");
  assert.ok(scenarioNode?.excerptTruncated);
  assert.equal(scenarioNode?.excerpt?.length, 281); // 280 code points + ellipsis

  setZh();
  const zh = render(h(CausalChain, { chain, onJumpGate: noop }));
  assert.ok(zh.includes('data-causal-chain="task:42"'));
  assert.ok(zh.includes("任务因果链"));
  assert.ok(zh.includes("展开完整摘录"));
  assert.ok(zh.includes('data-causal-jump="gate-log"'));
  assert.ok(zh.includes("定位门禁日志"));
  // The collapsed preview is the 280-char prefix plus ellipsis; the 1200-char
  // tail (and any 400-char window past the cap) never reaches the markup.
  assert.ok(zh.includes(`${"L".repeat(280)}…`));
  assert.ok(!zh.includes("L".repeat(400)), "long excerpt tail must be withheld");
  assert.ok(zh.includes("nightly-e2e")); // scenario title

  setEn();
  const en = render(h(CausalChain, { chain, onJumpGate: noop }));
  assert.ok(en.includes("Task causal chain"));
  assert.ok(en.includes("Expand excerpt"));
  assert.ok(en.includes("Locate gate log"));
  assert.ok(en.includes(`${"L".repeat(280)}…`));
  assert.ok(!en.includes("L".repeat(400)));
});

// ---------------------------------------------------------------------------
// 4. TraceView: empty and rich fixtures, both locales, non-throwing SVG.
// ---------------------------------------------------------------------------

test("TraceView renders empty and rich traces bilingually without throwing", () => {
  setZh();
  const emptyZh = render(
    h(TraceView, {
      events: [],
      executions: [],
      commands: emptyCommands,
      header: h("span", { "data-smoke-header": "trace-empty" }, "空 Trace"),
    }),
  );
  assert.ok(emptyZh.includes('data-smoke-header="trace-empty"'));
  assert.ok(emptyZh.includes('aria-label="会话 Trace"'));
  assert.ok(emptyZh.includes("<svg"), "TraceView draws an SVG axis even with no events");

  setEn();
  const emptyEn = render(
    h(TraceView, {
      events: [],
      executions: [],
      commands: emptyCommands,
      header: h("span", null, "Trace"),
    }),
  );
  assert.ok(emptyEn.includes('aria-label="Session trace"'));

  setZh();
  const richZh = render(
    h(TraceView, {
      events: richEvents(),
      executions: [],
      commands: emptyCommands,
      header: h("span", { "data-smoke-header": "trace-rich" }, "Rich Trace"),
    }),
  );
  assert.ok(richZh.includes('data-smoke-header="trace-rich"'));
  assert.ok(richZh.includes("工具调用"), "legend renders the tool kind in zh");
  assert.ok(richZh.includes("失败"), "legend renders the failed marker in zh");
  assert.match(richZh, /\d+ 已完成/, "span count line in zh");
  assert.ok(richZh.includes("<svg"));

  setEn();
  const richEn = render(
    h(TraceView, {
      events: richEvents(),
      executions: [],
      commands: emptyCommands,
      header: h("span", null, "Trace"),
    }),
  );
  assert.ok(richEn.includes("Tool call"), "legend renders the tool kind in en");
  assert.ok(richEn.includes("Failed"));
  assert.match(richEn, /\d+ done/, "span count line in en");
});

// ---------------------------------------------------------------------------
// 5. MissionTimeline: empty state and one populated mission lane, zh/en.
// ---------------------------------------------------------------------------

test("MissionTimeline renders the empty state and a populated lane bilingually", () => {
  const guards = new Map();

  setZh();
  const emptyZh = render(h(MissionTimeline, { missions: [], missionFilter: null, onMissionFilter: noop, guards }));
  assert.ok(emptyZh.includes("暂无任务"));
  assert.ok(emptyZh.includes("分配任务后会出现在这里"));

  setEn();
  const emptyEn = render(h(MissionTimeline, { missions: [], missionFilter: null, onMissionFilter: noop, guards }));
  assert.ok(emptyEn.includes("No tasks yet"));
  assert.ok(emptyEn.includes("Tasks appear here once one is assigned"));

  const missions = [missionFixture(6, [missionTaskFixture(16, "landed", [["assigned", 0], ["delivered", 1], ["landed", 2]])])];

  setZh();
  const populatedZh = render(
    h(MissionTimeline, { missions, holds: [], missionFilter: null, onMissionFilter: noop, guards }),
  );
  assert.ok(populatedZh.includes("Supply PA"), "lane carries the mission name");
  assert.ok(populatedZh.includes("常驻 supply"));
  assert.ok(populatedZh.includes("任务状态"));
  assert.ok(populatedZh.includes("1 个任务"));
  assert.ok(populatedZh.includes('aria-label="任务时间线"'));
  assert.ok(populatedZh.includes("<svg"));

  setEn();
  const populatedEn = render(
    h(MissionTimeline, { missions, holds: [], missionFilter: null, onMissionFilter: noop, guards }),
  );
  assert.ok(populatedEn.includes("Supply PA"));
  assert.ok(populatedEn.includes("Resident supply"));
  assert.ok(populatedEn.includes("Task state"));
  assert.ok(populatedEn.includes("1 task"));
  assert.ok(populatedEn.includes('aria-label="Missions timeline"'));
});

test("timeline separates the topic resident from a dispatched temporary worker and its output", () => {
  setZh();
  const task = {
    ...missionTaskFixture(17, "delivered", [["assigned", 0], ["delivered", 1]]),
    kind: "ephemeral", agent_id: "agent_worker_eval", session_id: "session_eval",
  };
  const mission = { ...missionFixture(7, [task]), objectives: { resident: "papers", backlog: "papers" } };
  const view = () => render(h(MissionTimeline, {
    missions: [mission], holds: [], missionFilter: null, onMissionFilter: noop, guards: new Map(),
  }));
  const dispatched = view();
  assert.ok(dispatched.includes("常驻 · papers"));
  assert.ok(dispatched.includes("临时 eval"));
  assert.ok(!dispatched.includes("最近输出"));
  mission.tasks[0].activity = { since_ms: T0 + 60000, at_ms: T0 + 61000, tool_calls: 1, event: "tool.started" };
  assert.ok(view().includes("最近输出"));
  setEn();
});

// ---------------------------------------------------------------------------
// 6. SessionStreamView: empty, rich turn, and the 45-step cap window.
// ---------------------------------------------------------------------------

test("SessionStreamView renders empty and rich feeds bilingually", () => {
  setZh();
  const emptyZh = render(
    h(SessionStreamView, { events: [], executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(emptyZh.includes("暂无步骤"));
  assert.ok(emptyZh.includes("步骤筛选"));
  assert.ok(emptyZh.includes("全部步骤"));

  setEn();
  const emptyEn = render(
    h(SessionStreamView, { events: [], executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(emptyEn.includes("No steps yet"));
  assert.ok(emptyEn.includes("Step filter"));
  assert.ok(emptyEn.includes("All"));

  setZh();
  const richZh = render(
    h(SessionStreamView, { events: richEvents(), executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(richZh.includes("Fix bug in Sidebar.tsx"), "prompt renders");
  assert.ok(richZh.includes("第 1 轮"));
  assert.ok(richZh.includes("web/src/components/Sidebar.tsx"));
  assert.ok(richZh.includes("1 失败"), "failed-step summary chip in zh");
  assert.ok(richZh.includes("node --test"));

  setEn();
  const richEn = render(
    h(SessionStreamView, { events: richEvents(), executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(richEn.includes("Prompt:"));
  assert.ok(richEn.includes("Turn 1"));
  assert.ok(richEn.includes("1 failed"));
});

test("SessionStreamView bounds a 45-step turn to the first 40 and offers the rest", () => {
  const events = longTurnEvents();

  setZh();
  const zh = render(
    h(SessionStreamView, { events, executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(zh.includes("45 步"), "turn header counts all 45 steps");
  assert.ok(zh.includes("step-0.ts"));
  assert.ok(zh.includes("step-39.ts"), "the 40th step (index 39) renders");
  assert.ok(!zh.includes("step-40.ts"), "step 41 is withheld by the cap");
  assert.ok(!zh.includes("step-44.ts"), "the last hidden step never renders");
  assert.ok(zh.includes("显示其余 5 步"), "zh cap footer names the hidden count");
  assert.ok(zh.includes('aria-expanded="false"'));

  setEn();
  const en = render(
    h(SessionStreamView, { events, executions: [], commands: emptyCommands, header: h("span", null, "Stream") }),
  );
  assert.ok(en.includes("45 steps"));
  assert.ok(en.includes("step-39.ts"));
  assert.ok(!en.includes("step-44.ts"));
  assert.ok(en.includes("Show 5 more steps"), "en cap footer names the hidden count");
});

// ---------------------------------------------------------------------------
// 7. ActionRequired integration: alert queue with badge/hint/toggle/command,
//    plus the null empty state and the error-only state.
// ---------------------------------------------------------------------------

test("ActionRequired renders the alert triage queue with causal badge and key hint in zh/en", () => {
  const items = [alertItemFixture()];

  setZh();
  const zh = render(h(ActionRequired, { items, actCount: 1, error: null, onOpenAgent: noop }));
  assert.ok(zh.includes("待你处理"));
  assert.ok(zh.includes('data-triage-list="acts"'));
  assert.ok(zh.includes('data-action-key="alert:command_failed:123"'));
  assert.ok(zh.includes('data-causal-status="main_red"'), "alert card carries the causal badge");
  assert.ok(zh.includes("主线红灯"));
  assert.ok(zh.includes("data-triage-hint"));
  assert.ok(zh.includes("展开预览"));
  assert.ok(zh.includes("属实"));
  assert.ok(zh.includes("误报"));
  assert.ok(zh.includes('data-triage-toggle="alert:command_failed:123"'));
  assert.ok(zh.includes("因果 / 证据"));
  // The read-only capability still shows the real CLI command.
  assert.ok(zh.includes("spawn alert judge command_failed:123 right"));
  assert.ok(zh.includes("cargo test"));

  setEn();
  const en = render(h(ActionRequired, { items, actCount: 1, error: null, onOpenAgent: noop }));
  assert.ok(en.includes("Action Required"));
  assert.ok(en.includes("1 to act on"));
  assert.ok(en.includes('data-causal-status="main_red"'));
  assert.ok(en.includes("Main red"));
  assert.ok(en.includes("toggle preview"));
  assert.ok(en.includes('data-triage-toggle="alert:command_failed:123"'));
  assert.ok(en.includes("Causal / evidence"));
  assert.ok(en.includes("spawn alert judge command_failed:123 right"));
});

test("ActionRequired renders nothing for an empty healthy queue and the error banner alone on failure", () => {
  setZh();
  const empty = render(h(ActionRequired, { items: [], actCount: 0, error: null, onOpenAgent: noop }));
  assert.equal(empty, "", "no items and no error -> the card returns null");

  setEn();
  const errorEn = render(
    h(ActionRequired, { items: [], actCount: 0, error: "smoke-boom", onOpenAgent: noop }),
  );
  assert.ok(errorEn.includes('role="status"'));
  assert.ok(errorEn.includes("Not updated: smoke-boom"));
  assert.ok(!errorEn.includes("data-triage-hint"), "no act queue means no key hint");
  assert.ok(!errorEn.includes("data-triage-list"));

  setZh();
  const errorZh = render(
    h(ActionRequired, { items: [], actCount: 0, error: "smoke-boom", onOpenAgent: noop }),
  );
  assert.ok(errorZh.includes("待处理列表未更新：smoke-boom"));
  assert.ok(!errorZh.includes("data-triage-hint"));
});

// ---------------------------------------------------------------------------
// 8. TriagePreview and TriageArmBar direct coverage: exact CLI verdict words.
// ---------------------------------------------------------------------------

test("TriagePreview renders the alert causal chain or plain evidence for other subjects", () => {
  setZh();
  const alertPreview = render(h(TriagePreview, { item: alertItemFixture() }));
  assert.ok(alertPreview.includes('data-causal-chain="alert:command_failed:123"'));
  assert.ok(alertPreview.includes('data-causal-jump="session-trace"'));

  const questionPreview = render(h(TriagePreview, { item: nonAlertItemFixture() }));
  assert.ok(questionPreview.includes("Which provider should we wire next?"));
  assert.ok(!questionPreview.includes("data-causal-chain"));
});

test("TriageArmBar shows the exact right/false CLI commands bilingually and nulls for non-alerts", () => {
  const item = alertItemFixture();

  setZh();
  const wrongZh = render(h(TriageArmBar, { item, verdict: "wrong", onCancel: noop }));
  assert.ok(wrongZh.includes('data-triage-arm="wrong"'));
  assert.ok(wrongZh.includes("判定：误报 · 按 Enter 确认（CLI: false）"));
  assert.ok(wrongZh.includes("spawn alert judge command_failed:123 false"));
  assert.ok(wrongZh.includes("浏览器无法直接执行判定"));
  assert.ok(wrongZh.includes("取消 (Esc)"));

  const rightZh = render(h(TriageArmBar, { item, verdict: "right", onCancel: noop }));
  assert.ok(rightZh.includes('data-triage-arm="right"'));
  assert.ok(rightZh.includes("判定：属实 · 按 Enter 确认"));
  assert.ok(rightZh.includes("spawn alert judge command_failed:123 right"));

  setEn();
  const wrongEn = render(h(TriageArmBar, { item, verdict: "wrong", onCancel: noop }));
  assert.ok(wrongEn.includes('data-triage-arm="wrong"'));
  assert.ok(wrongEn.includes("Judge: wrong · Enter to confirm (CLI: false)"));
  assert.ok(wrongEn.includes("spawn alert judge command_failed:123 false"));
  assert.ok(wrongEn.includes("The browser cannot run the judgment itself"));
  assert.ok(wrongEn.includes("Cancel (Esc)"));

  const rightEn = render(h(TriageArmBar, { item, verdict: "right", onCancel: noop }));
  assert.ok(rightEn.includes("Judge: right · Enter to confirm"));
  assert.ok(rightEn.includes("spawn alert judge command_failed:123 right"));

  const nonAlert = render(h(TriageArmBar, { item: nonAlertItemFixture(), verdict: "right", onCancel: noop }));
  assert.equal(nonAlert, "", "arm bar exists only for alert judgeable items");
});

test("#620 ActionRequired queues only active items, with Settle/Snooze, and folds Working, Snoozed and Settled", () => {
  const settled = { ...nonAlertItemFixture(), key: "q:settled", attention: { kind: "settled", settled_at_ms: T0 } };
  const snoozed = { ...nonAlertItemFixture(), key: "q:snoozed", attention: { kind: "snoozed", wake_at_ms: T0 + 1 } };
  const agents = [
    { session_id: "session_busy", agent_id: "agent_busy", bucket: "running", label: "busy worker" },
    { session_id: "session_idle", agent_id: "agent_idle", bucket: "idle", label: "idle worker" },
  ];
  setEn();
  const html = render(
    h(ActionRequired, { items: [alertItemFixture(), settled, snoozed], agents, actCount: 1, error: null, onOpenAgent: noop }),
  );
  assert.ok(html.includes('data-triage-settle="alert:command_failed:123"'), html);
  assert.ok(html.includes('data-triage-snooze="alert:command_failed:123"'));
  assert.ok(!html.includes('data-action-key="q:settled"'), "a settled item is not in the queue");
  assert.ok(!html.includes('data-action-key="q:snoozed"'), "a snoozed item is not in the queue");
  assert.ok(html.includes('data-triage-fold="working"') && html.includes("Working 1"));
  assert.ok(html.includes('data-triage-fold="snoozed"') && html.includes("Snoozed 1"));
  assert.ok(html.includes('data-triage-fold="settled"') && html.includes("Settled 1"));
  // Only settled items: the card still shows, so they can be woken.
  const folded = render(h(ActionRequired, { items: [settled], actCount: 0, error: null, onOpenAgent: noop }));
  assert.ok(folded.includes('data-triage-fold="settled"'), folded);
});

test("P1-5 a judged alert renders owner_judged badge with no judge command or arm bar in zh/en", () => {
  const judgedSubject = { ...alertItemFixture().subject, verdict: "right" };
  const judged = alertItemFixture({
    subject: judgedSubject,
    // The server still attaches the read-only judge capability shape in
    // some folds; here the judged card carries info_only, so no command is
    // rendered from the capability either.
    capability: { kind: "info_only" },
  });

  setZh();
  const zh = render(h(ActionRequired, { items: [judged], actCount: 1, error: null, onOpenAgent: noop }));
  assert.ok(zh.includes('data-causal-status="owner_judged"'), zh);
  assert.ok(zh.includes("Owner 已判定"));
  assert.ok(!zh.includes("spawn alert judge"), "a judged alert must not offer the judge command");
  assert.ok(!zh.includes("data-triage-arm"), "no pending arm is rendered for a judged alert");

  setEn();
  const en = render(h(ActionRequired, { items: [judged], actCount: 1, error: null, onOpenAgent: noop }));
  assert.ok(en.includes('data-causal-status="owner_judged"'), en);
  assert.ok(en.includes("Owner judged"));
  assert.ok(!en.includes("spawn alert judge"));
  assert.ok(!en.includes("data-triage-arm"));

  // The arm bar itself refuses a judged item even if a stale arm state were
  // handed to it directly.
  const arm = render(h(TriageArmBar, { item: judged, verdict: "right", onCancel: noop }));
  assert.equal(arm, "", "TriageArmBar renders nothing for an already-judged alert");

  // Direct chain parity: the same fixture through chainFromAlertAction is
  // owner_judged (the SSR badge above is driven by this).
  const chain = chainFromAlertAction(judged as never);
  assert.equal(chain?.status, "owner_judged");
});

// ---------------------------------------------------------------------------
// 9. GateChecks (ResourceStore-backed) first render is the bilingual loading
//    state; no fetch/retain runs under static markup.
// ---------------------------------------------------------------------------

test("GateChecks renders the bilingual reading state before the store snapshot lands", () => {
  setZh();
  const zh = render(h(GateChecks, { task: 42, settled: true }));
  assert.ok(zh.includes("读取中…"));
  assert.ok(!zh.includes("data-causal-chain"), "no detail data yet -> no chain");

  setEn();
  const en = render(h(GateChecks, { task: 42, settled: true }));
  assert.ok(en.includes("Reading…"));
  assert.ok(!en.includes("data-causal-chain"));
});

test("TerminalPanel renders auto-fit layout, flex-wrap header, and optional liveLayer without Fit/1:1 toggle", () => {
  setZh();
  const html = render(
    h(TerminalPanel, {
      title: "Screen",
      tag: "orb/t1",
      text: "claude: decided line",
      placeholder: "empty",
      controls: h("span", { "data-test-control": "live" }, "实时"),
      liveLayer: h("div", { className: "agent-observe-layer", "data-test-live": "yes" }),
    }),
  );
  assert.ok(!html.includes('role="radiogroup"'));
  assert.ok(!html.includes('data-radio-value="fit"'));
  assert.ok(!html.includes('data-radio-value="one-to-one"'));
  assert.ok(html.includes("flex-wrap"));
  assert.ok(html.includes("w-max min-w-full whitespace-pre"));
  assert.ok(html.includes('data-test-control="live"'));
  assert.ok(html.includes('data-test-live="yes"'));
});

test("AgentDetail SSR renders live screen card and wires matchAgentTerminal + AgentObserveViewport cleanly without mode/width toggles", () => {
  setZh();
  const agentFixture = {
    label: "supervisor",
    task_title: null,
    mission_name: null,
    session_id: "session_supervisor",
    agent_id: "supervisor",
    role: "supervisor",
    role_rank: 0,
    engine: "claude",
    live: true,
    execution_id: "exec_1",
    started_at_ms: T0,
    ended_at_ms: null,
    state: "WAITING",
    state_since_ms: T0,
    attention: false,
    judged_at_ms: T0,
    task: null,
    judgement: null,
    status: { kind: "idle", since_ms: T0 },
    delivered_task: null,
    activity: {
      current_tool: null,
      current_tool_summary: null,
      jobs: [],
      last_event_name: null,
      last_event_at_ms: null,
      turn_open: null,
      turn_at_ms: null,
      event_count: null,
      tool_calls: null,
      executions: null,
    },
  };
  const html = render(
    h(AgentDetail, {
      agent: agentFixture,
      name: "supervisor",
      onClose: noop,
      onOpenTimeline: noop,
    }),
  );
  assert.ok(html.includes("当前屏幕"));
  assert.ok(html.includes("判断时"));
  assert.ok(!html.includes('data-radio-value="fit"'));
  assert.ok(!html.includes('data-radio-value="one-to-one"'));
  assert.ok(!html.includes("data-detail-observe-mode"));

  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  assert.ok(source.includes("matchAgentTerminal"), "AgentDetail reuses matchAgentTerminal");
  assert.ok(source.includes("AgentObserveViewport"), "AgentDetail embeds live @xterm viewport");
  assert.ok(source.includes('reason: "terminal_exited"'), "AgentDetail stops observe mount on terminal_exited");
  assert.ok(!source.includes("data-detail-observe-mode"), "AgentDetail removes Live/Snapshot toggle");
  assert.ok(!source.includes("widthMode"), "AgentDetail removes widthMode state");
});

test("LiveBadge displays explicit connecting/reconnecting labels even when known=false and separates judged colsHint", async () => {
  const { LiveBadge } = await import("../src/components/Terminal.tsx");
  const {
    applyScopedAttachUpdate,
    makeInitialStreamScope,
    retryStreamScope,
    syncStreamScope,
  } = await import("../src/components/fleet/AgentDetail.tsx");
  const { IDLE_ATTACH_STATE } = await import("../src/agentAttach.ts");

  setEn();
  const connecting = render(
    h(LiveBadge, { live: false, known: false, label: "Connecting live…" }),
  );
  assert.ok(connecting.includes("Connecting live…"));

  const reconnecting = render(
    h(LiveBadge, { live: false, known: false, label: "Reconnecting…" }),
  );
  assert.ok(reconnecting.includes("Reconnecting…"));

  const unknownOmitted = render(h(LiveBadge, { live: false, known: false }));
  assert.ok(unknownOmitted.includes("…"));

  // Scope disappearance + same-address rediscovery must advance monotonic
  // attachmentId so replayed callbacks from an earlier attachment cannot
  // tear down the fresh stream.
  const scopeA = "session_supervisor\0orb/t1";
  const scopeEmpty = "session_supervisor\0";
  let state = makeInitialStreamScope(scopeA);
  const firstId = state.attachmentId;
  state = applyScopedAttachUpdate(state, firstId, scopeA, {
    kind: "live",
    reason: "live",
    canRetry: false,
    attempt: 0,
    maxAttempts: IDLE_ATTACH_STATE.maxAttempts,
  });
  assert.equal(state.attach.kind, "live");

  // Discovery returns 403 / empty -> scope resets cleanly and increments attachmentId.
  state = syncStreamScope(state, scopeEmpty);
  assert.equal(state.scopeKey, scopeEmpty);
  assert.equal(state.attach.kind, "idle");
  assert.ok(state.attachmentId > firstId);

  // Late callback from old attachmentId cannot poison empty scope.
  state = applyScopedAttachUpdate(state, firstId, scopeA, {
    kind: "fallback",
    reason: "terminal_exited",
    canRetry: false,
    attempt: 0,
    maxAttempts: IDLE_ATTACH_STATE.maxAttempts,
  });
  assert.equal(state.attach.kind, "idle");

  // Same address orb/t1 is rediscovered -> gets fresh attachmentId & goes live.
  state = syncStreamScope(state, scopeA);
  const secondId = state.attachmentId;
  assert.ok(secondId > firstId + 1);
  assert.equal(state.attach.kind, "idle");
  state = applyScopedAttachUpdate(state, secondId, scopeA, {
    kind: "live",
    reason: "live",
    canRetry: false,
    attempt: 0,
    maxAttempts: IDLE_ATTACH_STATE.maxAttempts,
  });
  assert.equal(state.attach.kind, "live");

  // Replaying instance 1's stale onTerminalExited on the SAME address orb/t1
  // after reconnect must NOT tear down instance 2.
  const afterStaleReplay = applyScopedAttachUpdate(state, firstId, scopeA, {
    kind: "fallback",
    reason: "terminal_exited",
    canRetry: false,
    attempt: 0,
    maxAttempts: IDLE_ATTACH_STATE.maxAttempts,
  });
  assert.equal(afterStaleReplay.attach.kind, "live");
  assert.equal(afterStaleReplay.attachmentId, secondId);

  // Retry bumps attachmentId so instance 2's stale callbacks cannot affect instance 3.
  const retried = retryStreamScope(afterStaleReplay, scopeA);
  assert.ok(retried.attachmentId > secondId);
  assert.equal(retried.attach.kind, "connecting");
  const afterOldSecond = applyScopedAttachUpdate(retried, secondId, scopeA, {
    kind: "fallback",
    reason: "terminal_exited",
    canRetry: false,
    attempt: 0,
    maxAttempts: IDLE_ATTACH_STATE.maxAttempts,
  });
  assert.equal(afterOldSecond.attach.kind, "connecting");
  assert.equal(afterOldSecond.attachmentId, retried.attachmentId);

  // AgentScreen passes colsHint only when live view is active.
  const detailSrc = readFileSync(
    new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url),
    "utf8",
  );
  assert.match(detailSrc, /colsHint=\{live \? \(matchedTerminal\?\.cols \?\? null\) : null\}/);
});

test("FeatureInspector, ActiveSpineView, and ArchitectureView render all 5 FeatureTruth variants and flag unverified_live_drift honestly", async () => {
  const { normalizeFeatureMap } = await import("../src/features.ts");
  const { buildFeatureMindMapTree, buildFileIndex, buildRelationIndex, buildActiveSpineModel } =
    await import("../src/featuresGraph.ts");
  const { buildArchitectureModel } = await import("../src/architectureModel.ts");
  const { FeatureInspector } = await import("../src/components/features/FeatureInspector.tsx");
  const { ActiveSpineView } = await import("../src/components/features/ActiveSpineView.tsx");
  const { ArchitectureView } = await import("../src/components/features/ArchitectureView.tsx");

  const commitA = "a1b2c3d4".repeat(5);
  const proofA = "sha256:" + "9".repeat(64);
  const rootProof = "sha256:" + "f".repeat(64);
  const map = normalizeFeatureMap({
    generated_at_ms: T0,
    missions: [
      {
        id: 9,
        text: "Single Truth Smoke",
        intent: [
          {
            id: "intent-live",
            statement: "Claims of live state derive from objective proof.",
            examples: ["a chain proof and deploy anchor"],
            counterexamples: [],
          },
        ],
        graph: {
          single_truth_counts: {
            undefined: 1,
            unproven: 2,
            verified: 1,
            live: 1,
            unverified_live_drift: 1,
          },
          single_truth_root_proof_hash: rootProof,
        },
        features: [
          { id: "cap-undef", title: "Undefined Cap", kind: "capability", single_truth: { kind: "undefined" } },
          {
            id: "cap-unproven",
            title: "Unproven Cap",
            kind: "capability",
            single_truth: {
              kind: "unproven",
              reason: "waiting on dependency cap-undef",
              missing_children: ["child-a"],
              unverified_dependencies: ["cap-undef"],
            },
          },
          {
            id: "cap-verified",
            title: "Verified Cap",
            kind: "capability",
            single_truth: { kind: "verified", commit: commitA, proof_hash: proofA },
          },
          {
            id: "cap-live",
            title: "Live Cap",
            kind: "capability",
            derives_from: ["intent-live"],
            single_truth: { kind: "live", commit: commitA, proof_hash: proofA, deploy_event: 77 },
            objective_rows: [
              {
                id: 12,
                title: "Live objective",
                status: "open",
                adt_contract: {
                  summary: "One closed enum",
                  types: ["enum Kind"],
                  invariants: ["No duplicate rows"],
                },
              },
            ],
          },
          {
            id: "cap-drift",
            title: "Drifted Cap",
            kind: "capability",
            single_truth: {
              kind: "unverified_live_drift",
              deploy_event: 76,
              reason: "landed task #42 on deploy anchor a1b2c3d4a1b2 lacks cryptographic chain proof",
            },
          },
          {
            id: "cap-missing-truth",
            title: "Missing Truth Cap",
            kind: "capability",
            live: true,
            verified: true,
            chain_verified: true,
          },
        ],
      },
    ],
  });
  const mission = map.missions[0];
  const tree = buildFeatureMindMapTree(mission);
  const fileIndex = buildFileIndex(mission.features);
  const relationIndex = buildRelationIndex(mission.features);

  assert.equal(tree.nodes["cap-missing-truth"].feature?.single_truth.kind, "unproven");

  setEn();
  for (const id of ["cap-undef", "cap-unproven", "cap-verified", "cap-live", "cap-drift", "cap-missing-truth"]) {
    const html = render(
      h(FeatureInspector, {
        mission,
        node: tree.nodes[id],
        tree,
        fileIndex,
        relationIndex,
        onSelectNode: noop,
        onOpenSession: noop,
        onClose: noop,
      }),
    );
    assert.ok(html.includes(`data-single-truth-panel="${tree.nodes[id].feature!.single_truth.kind}"`));
  }

  const missingHtml = render(
    h(FeatureInspector, {
      mission,
      node: tree.nodes["cap-missing-truth"],
      tree,
      fileIndex,
      relationIndex,
      onSelectNode: noop,
      onOpenSession: noop,
      onClose: noop,
    }),
  );
  assert.ok(missingHtml.includes('data-single-truth-panel="unproven"'));
  assert.ok(!missingHtml.includes('data-single-truth-panel="live"'));
  assert.ok(!missingHtml.includes('data-single-truth-panel="verified"'));
  assert.ok(!missingHtml.includes('data-single-truth-panel="unverified_live_drift"'));

  const liveHtml = render(
    h(FeatureInspector, {
      mission,
      node: tree.nodes["cap-live"],
      tree,
      fileIndex,
      relationIndex,
      onSelectNode: noop,
      onOpenSession: noop,
      onClose: noop,
    }),
  );
  assert.ok(liveHtml.includes(commitA));
  assert.ok(liveHtml.includes(proofA));
  assert.ok(liveHtml.includes("deploy #77"));
  assert.ok(liveHtml.includes(rootProof));
  // Rule ①: the capability's root intent is rendered beside its proof.
  assert.ok(liveHtml.includes("Root intent (Rule ①)"));
  assert.ok(liveHtml.includes("intent-live"));
  assert.ok(liveHtml.includes("Claims of live state derive from objective proof."));
  assert.ok(liveHtml.includes("ADT contract"));
  assert.ok(liveHtml.includes("One closed enum"));
  assert.ok(liveHtml.includes("enum Kind"));
  assert.ok(liveHtml.includes("No duplicate rows"));

  const { RootIntentBar } = await import("../src/components/features/RootIntentBar.tsx");
  const barHtml = render(
    h(RootIntentBar, {
      intent: mission.intent,
      features: mission.features,
      selected: { kind: "clause", clause_id: "intent-live" },
      onSelect: noop,
      onFocusCapability: noop,
    }),
  );
  assert.ok(barHtml.includes('data-root-intent="true"'));
  assert.ok(barHtml.includes('data-root-intent-clause="intent-live"'));
  assert.ok(barHtml.includes("Claims of live state derive from objective proof."));
  assert.ok(barHtml.includes("1 capability · 0 verified · 1 live"));
  assert.ok(barHtml.includes('aria-pressed="true"'));

  const driftHtml = render(
    h(FeatureInspector, {
      mission,
      node: tree.nodes["cap-drift"],
      tree,
      fileIndex,
      relationIndex,
      onSelectNode: noop,
      onOpenSession: noop,
      onClose: noop,
    }),
  );
  assert.ok(driftHtml.includes('data-single-truth-badge="unverified_live_drift"'));
  assert.ok(driftHtml.includes('data-drift-warning="true"'));
  assert.ok(driftHtml.includes("Live without proof"));
  assert.ok(driftHtml.includes("never Live; this is not a runtime failure"));

  const spineHtml = render(
    h(ActiveSpineView, {
      mission,
      model: buildActiveSpineModel(mission, relationIndex, null),
      selectedNodeId: null,
      onSelectFeature: noop,
      onResetFocus: noop,
      onOpenSession: noop,
    }),
  );
  assert.ok(spineHtml.includes('data-single-truth="unverified_live_drift"'));
  assert.ok(spineHtml.includes('data-single-truth="verified"'));

  setZh();
  const archHtml = render(
    h(ArchitectureView, {
      model: buildArchitectureModel(mission, relationIndex),
      selectedNodeId: null,
      onSelectFeature: noop,
      onJumpToMindMap: noop,
    }),
  );
  assert.ok(archHtml.includes('data-drift-warning="true"'));
  assert.ok(archHtml.includes("1 漂移"));
});

test("issue #622: with the live stream up, a board's failed read is that board's alone; the sidebar stays online", async (t) => {
  const { updateSseLinkState, resetLinkHealthForTests } = await import("../src/linkHealth.ts");
  const { LiveStatus } = await import("../src/components/ui.tsx");
  const { Sidebar } = await import("../src/components/Sidebar.tsx");
  const noop = (): void => {};
  const sidebar = (transport: unknown): string =>
    render(
      h(Sidebar, {
        view: "features",
        transport,
        attention: { count: 0, error: null },
        onNavigate: noop,
      }),
    );
  i18n.setLocale("en");
  resetLinkHealthForTests(true);
  updateSseLinkState("connected");
  // /api/features answered 500 while the stream is live.
  const board = render(h(LiveStatus, { error: "HTTP 500: Internal Server Error", label: "Updated" }));
  assert.ok(board.includes("Read failed (HTTP 500)"), board);
  assert.ok(!board.includes("Disconnected"), board);
  const online = sidebar({ kind: "connected" });
  assert.ok(!online.includes("Server unreachable"), "the sidebar never blames the server for one read");
  assert.ok(!sidebar({ kind: "probing" }).includes("Server unreachable"), "a probe is no outage");

  // The stream itself down past the grace: now the server is out of reach, on both.
  t.mock.timers.enable({ apis: ["setTimeout"] });
  updateSseLinkState("reconnecting", "Failed to fetch");
  t.mock.timers.tick(3_000);
  const down = render(h(LiveStatus, { error: "Failed to fetch", label: "Updated" }));
  assert.ok(down.includes("Disconnected"), down);
  const offline = sidebar({ kind: "backoff_reconnecting", attempt: 2, nextRetryAtMs: null, reason: "HTTP 503" });
  assert.ok(offline.includes("Server unreachable"), offline);
  resetLinkHealthForTests(true);
});

test("the Master drawer shows its page anchor and a readable transcript state", () => {
  const noop = (): void => {};
  setEn();
  const withContext = render(
    h(MasterDrawer, {
      onClose: noop,
      context: { kind: "mission", id: 7, title: "Wave A1" },
      onClearContext: noop,
    }),
  );
  assert.ok(withContext.includes("Context"), withContext);
  assert.ok(withContext.includes("Mission #7 · Wave A1"), withContext);
  assert.ok(withContext.includes("Clear context"), withContext);
  assert.ok(withContext.includes("Loading the conversation with Master"), withContext);
  assert.ok(!withContext.includes("{&quot;"), "never raw JSON");
  const plain = render(h(MasterDrawer, { onClose: noop }));
  assert.ok(!plain.includes("Clear context"), "no anchor, no chip");
  setZh();
  const zh = render(
    h(MasterDrawer, {
      onClose: noop,
      context: { kind: "feature", id: "cap-web-dashboard", title: "Dashboard" },
    }),
  );
  assert.ok(zh.includes("上下文"), zh);
  assert.ok(zh.includes("功能 · cap-web-dashboard · Dashboard"), zh);
  setEn();
});

test("#738 Automation, Settings, NewChatDialog and ProjectContextBar honour read-only gating and project policy", () => {
  const mission = {
    ...missionFixture(6, [missionTaskFixture(16, "delivered", [["assigned", 0], ["delivered", 1]])]),
    budget: { minutes: 45, tool_calls: 120 },
    hold: null,
    halt: null,
    paused: null,
    objectives: { resident: "supply", backlog: "supply" },
  };
  const missionsPoll = {
    data: { generated_at_ms: T0, missions: [mission], residents: [], holds: [] },
    error: null,
    checkedAt: T0,
  };
  const homePoll = { data: null, error: null, checkedAt: null };

  setZh();
  const autoOp = render(
    h(AutomationView, { missions: missionsPoll, home: homePoll, readOnly: false, onNavigateHash: noop }),
  );
  assert.ok(autoOp.includes("任务线"), autoOp);
  assert.ok(autoOp.includes("最近运行记录"), autoOp);
  assert.ok(autoOp.includes("调用链") && autoOp.includes("评级"), "Automation links to trace and grading");
  assert.ok(autoOp.includes("暂停"), "operator sees real Pause control on active task line");

  const autoRo = render(
    h(AutomationView, { missions: missionsPoll, home: homePoll, readOnly: true, onNavigateHash: noop }),
  );
  assert.ok(!autoRo.includes("暂停"), "read-only Automation hides mutating Pause button");
  assert.ok(!autoRo.includes("问主控"), "read-only Automation hides Ask Master button");

  const settingsPolicies = render(
    h(SettingsView, {
      missions: missionsPoll,
      authSession: { authenticated: true, principal: "viewer", role: "viewer", can_mutate: false, persistent: false, expires_at_ms: null, cookie_bound: false, device: null },
      readOnly: true,
      onOpenDevices: noop,
      onNavigateHash: noop,
    }),
  );
  assert.ok(settingsPolicies.includes("只读访客"), settingsPolicies);
  assert.ok(settingsPolicies.includes("Supply PA"), settingsPolicies);

  const chatOp = render(
    h(NewChatDialog, {
      missions: [mission],
      initialMissionId: 6,
      catalog: null,
      role: { kind: "operator" },
      onClose: noop,
    }),
  );
  assert.ok(chatOp.includes("已默认继承"), chatOp);
  assert.ok(chatOp.includes('data-testid="new-chat-delivery"'), "operator sees real delivery mode selector");
  assert.ok(chatOp.includes('data-testid="new-chat-submit"'), "operator sees submit button");
  assert.ok(!chatOp.includes('data-testid="toggle-policy-override"'), "fake policy-override toggle is gone");

  const chatRo = render(
    h(NewChatDialog, {
      missions: [mission],
      initialMissionId: 6,
      catalog: null,
      role: { kind: "viewer", expiresAtMs: T0 + 60_000 },
      onClose: noop,
    }),
  );
  assert.ok(chatRo.includes("已默认继承"), "read-only can inspect inherited policy");
  assert.ok(!chatRo.includes('data-testid="new-chat-delivery"'), "read-only hides delivery mode selector");
  assert.ok(!chatRo.includes('data-testid="toggle-policy-override"'), "fake override controls do not exist");
  assert.ok(!chatRo.includes('data-testid="new-chat-submit"'), "read-only hides submit button");

  const bar = render(
    h(ProjectContextBar, {
      context: { missionId: 6, taskId: 16, from: "#/missions?mission=6&task=16" },
      missions: [mission],
      onNavigateHash: noop,
    }),
  );
  assert.ok(bar.includes("返回项目：Supply PA"), bar);
  setEn();
});
