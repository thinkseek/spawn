// Static-markup render smoke for Wave 5 Track 5B + #738/#620/#622.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

function installBrowserShim(): void {
  const storage = new Map<string, string>();
  const store = {
    getItem: (k: string) => (storage.has(k) ? (storage.get(k) as string) : null),
    setItem: (k: string, v: string) => void storage.set(k, String(v)),
    removeItem: (k: string) => void storage.delete(k),
    clear: () => void storage.clear(),
    key: (i: number) => Array.from(storage.keys())[i] ?? null,
    get length() {
      return storage.size;
    },
  };
  const noop = (): void => {};
  const matchMedia = (media: string) => ({
    matches: false, media, onchange: null,
    addListener: noop, removeListener: noop, addEventListener: noop, removeEventListener: noop,
    dispatchEvent: () => false,
  });
  const win = {
    localStorage: store, sessionStorage: store, matchMedia,
    addEventListener: noop, removeEventListener: noop, dispatchEvent: () => false,
    location: {
      href: "http://smoke.test/", origin: "http://smoke.test", protocol: "http:",
      host: "smoke.test", hostname: "smoke.test", port: "", pathname: "/", search: "", hash: "",
    },
    history: { replaceState: noop, pushState: noop },
    requestAnimationFrame: (cb: (t: number) => void) => setTimeout(() => cb(performance.now()), 0),
    cancelAnimationFrame: (id: ReturnType<typeof setTimeout>) => clearTimeout(id),
    setTimeout, clearTimeout, setInterval, clearInterval,
    innerWidth: 1280, innerHeight: 800, devicePixelRatio: 1,
  };
  for (const [k, value] of [
    ["window", win], ["localStorage", store], ["sessionStorage", store], ["matchMedia", matchMedia],
  ] as const) {
    Object.defineProperty(globalThis, k, { value, configurable: true, writable: true });
  }
}

installBrowserShim();

const ReactNs = await import("react");
const React = (ReactNs as { default?: typeof ReactNs }).default ?? ReactNs;
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { CausalStatusBadge, CausalChain } = await import("../src/components/causal/CausalChain.tsx");
const { InboxView } = await import("../src/components/inbox/InboxView.tsx");
const { AttentionEntryBanner, SystemStatusHero } = await import("../src/components/home/Home.tsx");
const { UpgradeNotices } = await import("../src/components/home/UpgradeNotices.tsx");
const { ContextDetails } = await import("../src/components/home/TriagePanel.tsx");
const { TraceView } = await import("../src/components/trace/TraceView.tsx");
const { MissionTimeline } = await import("../src/components/missions/MissionTimeline.tsx");
const { SessionStreamView } = await import("../src/components/trace/SessionStreamView.tsx");
const { GateChecks } = await import("../src/components/missions/TaskGate.tsx");
const { TerminalPanel } = await import("../src/components/Terminal.tsx");
const { AgentDetail } = await import("../src/components/fleet/AgentDetail.tsx");
const { MasterDrawer } = await import("../src/components/MasterDrawer.tsx");
const { AutomationView } = await import("../src/components/automation/AutomationView.tsx");
const { SettingsView } = await import("../src/components/settings/SettingsView.tsx");
const { ProjectContextBar } = await import("../src/components/WorkspaceChrome.tsx");
const { NewChatDialog } = await import("../src/components/NewChatDialog.tsx");
const { SwarmOverview } = await import("../src/components/agents/SwarmOverview.tsx");
const { CAUSAL_STATUS_WORDS, chainFromTaskDetail } = await import("../src/causalTrace.ts");

// eslint-disable-next-line @typescript-eslint/no-explicit-any
type AnyProps = Record<string, any>;
const h = (type: unknown, props: AnyProps | null = null, ...children: unknown[]) =>
  React.createElement(type as never, props as never, ...(children as never[]));
const render = (el: unknown) => renderToStaticMarkup(el as Parameters<typeof renderToStaticMarkup>[0]);
const renderAt = (locale: "zh" | "en", comp: unknown, props: AnyProps) => {
  i18n.setLocale(locale);
  return render(h(comp, props));
};
const hasAll = (html: string, needles: readonly string[]) => {
  for (const n of needles) assert.ok(html.includes(n), `expected ${JSON.stringify(n)}`);
};
const lacksAll = (html: string, needles: readonly string[]) => {
  for (const n of needles) assert.ok(!html.includes(n), `unexpected ${JSON.stringify(n)}`);
};
const noop = (): void => {};

const T0 = 1_700_000_000_000;
const SHA40 = "abcdef1234567890abcdef1234567890abcdef12";
const BASE40 = "0123456789abcdef0123456789abcdef01234567";
const emptyCommands = new Map<string, unknown>();

const gateFixture = (o: AnyProps = {}): AnyProps => ({
  verdict: "rejected", reason: null, metric: null, candidate: null, at_ms: 1_000, log: null, ...o,
});

const taskDetailFixture = (o: AnyProps = {}): AnyProps => ({
  id: 42, mission_id: 7, kind: "objective", agent_id: "agent_w1", session_id: "session_worker_w1_7",
  state: "accepted", revisions: 3, objective: 11, candidate: SHA40, base: BASE40,
  metric: "tests", scenario: "nightly-e2e", brief: "brief", review_note: null, created_by: "integrator",
  created_at_ms: T0, delivered_at_ms: T0 + 1_000, updated_at_ms: T0 + 2_000,
  report: "## Report\n\nAll checks ran.", gate_log: null,
  gates: [gateFixture({ at_ms: T0 + 1_000, reason: "first red", log: "round 1 failure" })],
  ...o,
});

const alertItemFixture = (o: AnyProps = {}): AnyProps => ({
  key: "alert:command_failed:123", tone: "act", since_ms: T0,
  session_id: "session_worker_w1_7", agent_id: "agent_w1",
  subject: {
    kind: "alert", alert_key: "command_failed:123", alert_kind: "command_failed",
    subject: "session_worker_w1_7", text: "command `cargo test` exited 1",
  },
  capability: { kind: "inline_text", session_id: "session_worker_w1_7", command: null },
  attention: { kind: "active" },
  ...o,
});

const nonAlertItemFixture = (): AnyProps => ({
  key: "q:1", tone: "act", since_ms: T0, session_id: "session_worker_w1_7", agent_id: "agent_w1",
  subject: { kind: "supervisor_question", text: "Which provider should we wire next?" },
  capability: { kind: "inline_text", session_id: "session_worker_w1_7", command: null }, attention: { kind: "active" },
});

const eventFixture = (
  id: number, atMs: number, name: string, detail: unknown = {},
  executionId: string | null = "exec_1", source = "claude",
): AnyProps => ({
  event_id: id, session_seq: id, recorded_at_ms: atMs, source, execution_id: executionId, event_name: name, detail,
});

function richEvents(): AnyProps[] {
  const t0 = 1_794_224_000_000;
  const rows: Array<[number, string, unknown, string?]> = [
    [1, "message.received", { prompt: "Fix bug in Sidebar.tsx" }],
    [2, "agent.thinking", { thinking: "Inspect Sidebar drawer state first" }],
    [3, "tool.started", { tool_name: "Read", tool_use_id: "t_r1", summary: "web/src/components/Sidebar.tsx" }],
    [4, "tool.completed", { tool_use_id: "t_r1" }],
    [5, "tool.started", { tool_name: "Read", tool_use_id: "t_r2", summary: "web/src/components/Sidebar.tsx" }],
    [6, "tool.completed", { tool_use_id: "t_r2" }],
    [7, "tool.started", { tool_name: "Edit", tool_use_id: "t_e1", summary: "web/src/components/Sidebar.tsx" }],
    [8, "tool.completed", { tool_use_id: "t_e1" }],
    [9, "tool.started", { tool_name: "Bash", tool_use_id: "t_b1", summary: "node --test" }],
    [45, "tool.failed", { tool_use_id: "t_b1", error: "exit 1" }],
    [46, "artifact.committed", { branch: "feat/ui", commit: "abcdef1234567890", reason: "turn_stopped" }, "bridge"],
    [47, "model.usage", { input_tokens: 1200, output_tokens: 350, cache_read_tokens: 500 }],
    [48, "turn.stopped", { input_tokens: 100, output_tokens: 50 }],
    [60, "message.received", {}],
    [80, "turn.stopped", {}],
  ];
  return rows.map(([sec, name, detail, src], i) => eventFixture(i + 1, t0 + sec * 1_000, name, detail, "exec_1", src));
}

function longTurnEvents(): AnyProps[] {
  const events: AnyProps[] = [eventFixture(1, T0 + 1_000, "message.received", { prompt: "Long single turn" })];
  for (let i = 0; i < 45; i += 1) {
    events.push(
      eventFixture(2 + i * 2, T0 + 2_000 + i * 100, "tool.started", {
        tool_name: "Read", tool_use_id: `tr_${i}`, summary: `step-${i}.ts`,
      }),
      eventFixture(3 + i * 2, T0 + 2_050 + i * 100, "tool.completed", { tool_use_id: `tr_${i}` }),
    );
  }
  events.push(eventFixture(92, T0 + 60_000, "turn.stopped", {}));
  return events;
}

function missionTaskFixture(id: number, state: string, rows: Array<[string, number, string?]>): AnyProps {
  const stages = rows.map(([stage, at, verdict], i) => ({
    stage, verdict: verdict ?? null, at_ms: T0 + at * 60_000,
    took_ms: i === 0 ? null : (at - rows[i - 1][1]) * 60_000,
  }));
  return {
    id, kind: "resident", agent_id: "agent_resident_supply", session_id: "session_resident_supply",
    brief: "Do the thing", state, raw_state: state, revisions: 0, review_note: null, report: null,
    candidate: null, objective: null, metric: null, last_gate: null, activity: null, stages,
    model: "default", created_by: "spawn-integrate",
    created_at_ms: stages[0]?.at_ms ?? T0, updated_at_ms: stages.at(-1)?.at_ms ?? T0,
  };
}

const missionFixture = (id: number, tasks: AnyProps[]): AnyProps => ({
  id, text: "Supply PA: give every provider an AI business agent", origin: "human", sources: [],
  state: "active", summary: null, gate: "/gate/scenarios", accept: "gate", budget: null,
  baseline: null, halted: null, objectives: null, created_at_ms: T0, updated_at_ms: T0, tasks,
});

test("CausalStatusBadge renders every disposition token with bilingual words", () => {
  for (const status of ["owner_judged", "holding", "main_red", "flaky"] as const) {
    for (const loc of ["zh", "en"] as const) {
      const html = renderAt(loc, CausalStatusBadge, { status });
      hasAll(html, [`data-causal-status="${status}"`, CAUSAL_STATUS_WORDS[status][loc]]);
    }
  }
});

test("Fleet converges mixed ops alerts into one unified inbox bar instead of scattered chips", () => {
  const home = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const alerts = ["credential_health", "archive_failed", "source_main_red", "server_error"]
    .map((kind) => ({ key: kind, kind, subject: "host" }));
  const status = { ...home.system_status, tone: "attention", reasons: [{ kind: "ops_alert", alerts }], ops_handling: [] };
  const props = { ...home, status, alwaysOn: home.always_on, onShowAgents: noop, onShowMissions: noop };
  const zh = renderAt("zh", SystemStatusHero, props);
  hasAll(zh, ['data-testid="system-ops-alerts"', 'data-testid="home-ops-inbox-link"', 'href="#/inbox"', "4 类运维告警", "统一查看与处置"]);
  lacksAll(zh, ['href="#/settings/subscriptions"', 'href="#/missions"', 'data-testid="system-reasons"', "运维告警 · "]);
  hasAll(renderAt("en", SystemStatusHero, props), ["4 ops alerts", "View &amp; handle in Inbox", "Credential health check failed"]);
});

test("SystemStatusHero renders calm compact recovering bar with inspectable ops toggle and never reports green", () => {
  const home = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const status = {
    ...home.system_status,
    tone: "recovering",
    reasons: [],
    ops_handling: [
      {
        key: "server_error:serve:1",
        kind: "server_error",
        subject: "spawn-serve",
        text: "http 500 on /api/x",
        handler: "supervisor",
        fired_at_ms: T0,
      },
    ],
  };
  const props = { ...home, compact: true, status, alwaysOn: home.always_on, onShowAgents: noop, onShowMissions: noop };
  const zh = renderAt("zh", SystemStatusHero, props);
  hasAll(zh, ['data-testid="system-tone"', "自动处置中", 'data-testid="ops-handling-toggle"', "1 项运维自愈中"]);
  lacksAll(zh, ["运行正常", "需要关注", "系统降级", 'data-testid="system-reasons"']);
  const en = renderAt("en", SystemStatusHero, props);
  hasAll(en, ["Self-healing", "1 auto-handling"]);
  lacksAll(en, ["Healthy", "Attention", "Degraded"]);
});

test("CausalChain task inspector bounds a long excerpt and offers expand + gate jump", () => {
  const detail = taskDetailFixture({
    gates: [gateFixture({ at_ms: T0 + 1_000, reason: "first red", log: "L".repeat(1_200) })],
  });
  const chain = chainFromTaskDetail(detail);
  assert.equal(chain.id, "task:42");
  assert.equal(chain.status, "main_red");
  const scenarioNode = chain.nodes.find((n) => n.stage === "failing_scenario");
  assert.ok(scenarioNode?.excerptTruncated);
  assert.equal(scenarioNode?.excerpt?.length, 281);

  const prefix = `${"L".repeat(280)}…`;
  const zh = renderAt("zh", CausalChain, { chain, onJumpGate: noop });
  hasAll(zh, ['data-causal-chain="task:42"', "任务因果链", "展开完整摘录", 'data-causal-jump="gate-log"', "定位门禁日志", prefix, "nightly-e2e"]);
  lacksAll(zh, ["L".repeat(400)]);

  const en = renderAt("en", CausalChain, { chain, onJumpGate: noop });
  hasAll(en, ["Task causal chain", "Expand excerpt", "Locate gate log", prefix]);
  lacksAll(en, ["L".repeat(400)]);
});

test("TraceView renders empty and rich traces bilingually without throwing", () => {
  const base = { executions: [], commands: emptyCommands };
  hasAll(renderAt("zh", TraceView, { ...base, events: [], header: h("span", { "data-smoke-header": "trace-empty" }, "空 Trace") }), [
    'data-smoke-header="trace-empty"', 'aria-label="会话 Trace"', "<svg",
  ]);
  hasAll(renderAt("en", TraceView, { ...base, events: [], header: h("span", null, "Trace") }), ['aria-label="Session trace"']);

  const richZh = renderAt("zh", TraceView, { ...base, events: richEvents(), header: h("span", { "data-smoke-header": "trace-rich" }, "Rich Trace") });
  hasAll(richZh, ['data-smoke-header="trace-rich"', "工具调用", "失败", "<svg"]);
  assert.match(richZh, /\d+ 已完成/);

  const richEn = renderAt("en", TraceView, { ...base, events: richEvents(), header: h("span", null, "Trace") });
  hasAll(richEn, ["Tool call", "Failed"]);
  assert.match(richEn, /\d+ done/);
});

test("MissionTimeline renders the empty state and a populated lane bilingually", () => {
  const base = { missionFilter: null, onMissionFilter: noop, guards: new Map() };
  hasAll(renderAt("zh", MissionTimeline, { ...base, missions: [] }), ["暂无任务", "分配任务后会出现在这里"]);
  hasAll(renderAt("en", MissionTimeline, { ...base, missions: [] }), ["No tasks yet", "Tasks appear here once one is assigned"]);

  const missions = [missionFixture(6, [missionTaskFixture(16, "landed", [["assigned", 0], ["delivered", 1], ["landed", 2]])])];
  hasAll(renderAt("zh", MissionTimeline, { ...base, missions, holds: [] }), [
    "Supply PA", "常驻 supply", "任务状态", "1 个任务", 'aria-label="任务时间线"', "<svg",
  ]);
  hasAll(renderAt("en", MissionTimeline, { ...base, missions, holds: [] }), [
    "Supply PA", "Resident supply", "Task state", "1 task", 'aria-label="Missions timeline"',
  ]);
});

test("timeline separates the topic resident from a dispatched temporary worker and its output", () => {
  const task = {
    ...missionTaskFixture(17, "delivered", [["assigned", 0], ["delivered", 1]]),
    kind: "ephemeral", agent_id: "agent_worker_eval", session_id: "session_eval",
  };
  const mission = { ...missionFixture(7, [task]), objectives: { resident: "papers", backlog: "papers" } };
  const view = () => renderAt("zh", MissionTimeline, {
    missions: [mission], holds: [], missionFilter: null, onMissionFilter: noop, guards: new Map(),
  });
  const dispatched = view();
  hasAll(dispatched, ["常驻 · papers", "临时 eval"]);
  lacksAll(dispatched, ["最近输出"]);
  mission.tasks[0].activity = { since_ms: T0 + 60_000, at_ms: T0 + 61_000, tool_calls: 1, event: "tool.started" };
  hasAll(view(), ["最近输出"]);
  i18n.setLocale("en");
});

test("SessionStreamView renders empty and rich feeds bilingually", () => {
  const base = { executions: [], commands: emptyCommands, header: h("span", null, "Stream") };
  hasAll(renderAt("zh", SessionStreamView, { ...base, events: [] }), ["暂无步骤", "步骤筛选", "全部步骤"]);
  hasAll(renderAt("en", SessionStreamView, { ...base, events: [] }), ["No steps yet", "Step filter", "All"]);
  hasAll(renderAt("zh", SessionStreamView, { ...base, events: richEvents() }), [
    "Fix bug in Sidebar.tsx", "第 1 轮", "web/src/components/Sidebar.tsx", "1 失败", "node --test",
  ]);
  hasAll(renderAt("en", SessionStreamView, { ...base, events: richEvents() }), ["Prompt:", "Turn 1", "1 failed"]);
});

test("SessionStreamView bounds a 45-step turn to the first 40 and offers the rest", () => {
  const props = { events: longTurnEvents(), executions: [], commands: emptyCommands, header: h("span", null, "Stream") };
  const zh = renderAt("zh", SessionStreamView, props);
  hasAll(zh, ["45 步", "step-0.ts", "step-39.ts", "显示其余 5 步", 'aria-expanded="false"']);
  lacksAll(zh, ["step-40.ts", "step-44.ts"]);

  const en = renderAt("en", SessionStreamView, props);
  hasAll(en, ["45 steps", "step-39.ts", "Show 5 more steps"]);
  lacksAll(en, ["step-44.ts"]);
});

test("Inbox offers direct decisions without inferred verdicts or dismissal", () => {
  const props = { items: [alertItemFixture()], actCount: 1, error: null, onOpenAgent: noop };
  const zh = renderAt("zh", InboxView, props);
  hasAll(zh, ["待处理中心", 'data-triage-list="act"', "Agent 等待", "直接回复", "cargo test",
    "j/k 移动 · 1-9 选择 · e 延后", "继续推进", "先汇报当前进展", "延后 1 小时", "发送回复"]);
  lacksAll(zh, ["data-causal-status", "主线红灯", "属实", "误报", "spawn alert judge", "data-triage-settle", "重启任务"]);
  const task = missionTaskFixture(7, "delivered", []);
  const fleet = { data: { agents: [{ session_id: props.items[0].session_id, delivered_task: { id: 7 } }] } };
  const missions = { data: { missions: [missionFixture(1, [task])] } };
  hasAll(renderAt("en", InboxView, { ...props, fleet, missions }), ["Restart task", "Report progress first"]);
  lacksAll(renderAt("en", InboxView, { ...props, fleet, missions, readOnly: true }), ["Restart task", "Send reply", "Snooze 1h"]);
});

test("all choices render, with shortcuts only for the first nine", () => {
  const options = Array.from({ length: 10 }, (_, i) => ({ id: String(i), label: `Answer ${i + 1}`, danger: i === 0, action: "keys", keys: ["1"] }));
  const item = alertItemFixture({
    subject: { kind: "prompt", approval_kind: "permission", label: "Permission", summary: "Write?", excerpt: "" },
    capability: { kind: "choices", approval_id: "p", session_id: "session_worker_w1_7", options },
  });
  const zh = renderAt("zh", InboxView, { items: [item], actCount: 1, error: null, onOpenAgent: noop });
  hasAll(zh, ["权限审批", "10 个选项", "Answer 10", 'aria-keyshortcuts="9"', "text-destructive"]);
  lacksAll(zh, ['aria-keyshortcuts="10"', "data-triage-settle", "data-card-settle"]);
});

test("InboxView renders calm empty state on inbox zero and error banner on failure; AttentionEntryBanner hides when empty", () => {
  const supIdle = { state: { kind: "not_started", reason: { kind: "not_configured" } }, latest_notes: [], all_notes: [], all_notes_count: 0 };
  assert.equal(renderAt("zh", AttentionEntryBanner, { items: [], actCount: 0, supervisor: supIdle, onOpenInbox: noop }), "");
  hasAll(renderAt("zh", AttentionEntryBanner, { items: [alertItemFixture()], actCount: 1, supervisor: supIdle, onOpenInbox: noop }), [
    'data-testid="home-attention-banner"', "1 项待你处理", "去待处理中心",
  ]);
  const supAsking = {
    ...supIdle,
    state: { kind: "needs_human", session_id: "session_worker_w1_7", question: "是否继续发布？" },
  };
  hasAll(renderAt("zh", AttentionEntryBanner, { items: [alertItemFixture()], actCount: 1, supervisor: supAsking, onOpenInbox: noop }), [
    "是否继续发布？", "去回复",
  ]);
  hasAll(renderAt("en", AttentionEntryBanner, { items: [alertItemFixture()], actCount: 1, supervisor: supAsking, onOpenInbox: noop }), [
    "是否继续发布？", "Reply",
  ]);
  const home = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const statusWithHuman = {
    ...home.system_status,
    tone: "attention",
    reasons: [{ kind: "human_action_needed", count: 1 }],
    ops_handling: [],
  };
  const deduped = renderAt("zh", SystemStatusHero, { ...home, bannerShown: true, status: statusWithHuman, alwaysOn: home.always_on, onShowAgents: noop, onShowMissions: noop });
  lacksAll(deduped, ['data-testid="system-reasons"', "1 项待你处理"]);
  hasAll(renderAt("zh", SystemStatusHero, { ...home, bannerShown: false, status: statusWithHuman, alwaysOn: home.always_on, onShowAgents: noop, onShowMissions: noop }), [
    'data-testid="system-reasons"', "1 项待你处理",
  ]);
  hasAll(renderAt("zh", InboxView, { items: [], actCount: 0, error: null, onOpenAgent: noop }), ["所有待处理事项已清空"]);
  const errProps = { items: [], actCount: 0, error: "smoke-boom", onOpenAgent: noop };
  const errorEn = renderAt("en", InboxView, errProps);
  hasAll(errorEn, ['role="status"', "Not updated: smoke-boom"]);
  lacksAll(errorEn, ["data-triage-hint", "data-triage-list"]);
  const errorZh = renderAt("zh", InboxView, errProps);
  hasAll(errorZh, ["待处理列表未更新：smoke-boom"]);
  lacksAll(errorZh, ["data-triage-hint"]);
});

test("structured context presents evidence without a causal badge", () => {
  const item = alertItemFixture();
  const alert = renderAt("zh", ContextDetails, { item, text: item.subject.text });
  hasAll(alert, ["cargo test"]);
  lacksAll(alert, ["data-causal-chain", "data-causal-status"]);
  const question = nonAlertItemFixture();
  hasAll(renderAt("en", ContextDetails, { item: question, text: question.subject.text }), ["Which provider should we wire next?"]);
});

test("ContextDetails phase labels fall back safely for prototype-chain keys", () => {
  for (const key of ["constructor", "toString", "__proto__"]) {
    const item = alertItemFixture({
      subject: {
        kind: "task_stall", task: 7, task_state: key, job: "job", job_state: key, reason: "stuck", node: null,
      },
    });
    const html = renderAt("zh", ContextDetails, { item, text: "stalled" });
    hasAll(html, [key]);
    assert.equal(html.includes("function"), false);
  }
});

test("#620 InboxView queues only active items, with snooze, and folds Working, Snoozed and Settled", () => {
  const settled = { ...nonAlertItemFixture(), key: "q:settled", attention: { kind: "settled", settled_at_ms: T0 } };
  const snoozed = { ...nonAlertItemFixture(), key: "q:snoozed", attention: { kind: "snoozed", wake_at_ms: T0 + 1 } };
  const agents = [
    { session_id: "session_busy", agent_id: "agent_busy", bucket: "running", label: "busy worker" },
    { session_id: "session_idle", agent_id: "agent_idle", bucket: "idle", label: "idle worker" },
  ];
  const html = renderAt("en", InboxView, {
    items: [alertItemFixture(), settled, snoozed], agents, actCount: 1, error: null, onOpenAgent: noop,
  });
  hasAll(html, [
    'data-triage-snooze="alert:command_failed:123"',
    'data-triage-fold="working"', "Working 1", 'data-triage-fold="snoozed"', "Snoozed 1",
    'data-triage-fold="settled"', "Acknowledged 1",
  ]);
  lacksAll(html, ['data-action-key="q:settled"', 'data-action-key="q:snoozed"']);
  hasAll(renderAt("en", InboxView, { items: [settled], actCount: 0, error: null, onOpenAgent: noop }), [
    'data-triage-fold="settled"',
  ]);
});

test("only an informational item offers acknowledgment and an optional command", () => {
  const item = alertItemFixture({ tone: "know", capability: { kind: "read_only", command: "spawn task restart --id 1" } });
  const html = renderAt("zh", InboxView, { items: [item], actCount: 0, error: null, onOpenAgent: noop });
  hasAll(html, ["知道了", "spawn task restart --id 1", 'data-triage-list="know"']);
  assert.equal(html.match(/data-triage-settle=/g)?.length, 1);
  lacksAll(html, ["data-card-settle", "发送回复", "data-causal-status"]);
});

test("GateChecks renders the bilingual reading state before the store snapshot lands", () => {
  for (const [loc, word] of [["zh", "读取中…"], ["en", "Reading…"]] as const) {
    const html = renderAt(loc, GateChecks, { task: 42, settled: true });
    hasAll(html, [word]);
    lacksAll(html, ["data-causal-chain"]);
  }
});

test("TerminalPanel renders auto-fit layout, flex-wrap header, and optional liveLayer without Fit/1:1 toggle", () => {
  const html = renderAt("zh", TerminalPanel, {
    title: "Screen", tag: "orb/t1", text: "claude: decided line", placeholder: "empty",
    controls: h("span", { "data-test-control": "live" }, "实时"),
    liveLayer: h("div", { className: "agent-observe-layer", "data-test-live": "yes" }),
  });
  lacksAll(html, ['role="radiogroup"', 'data-radio-value="fit"', 'data-radio-value="one-to-one"']);
  hasAll(html, ["flex-wrap", "w-max min-w-full whitespace-pre", 'data-test-control="live"', 'data-test-live="yes"']);
});

test("AgentDetail SSR renders live screen card and wires matchAgentTerminal + AgentObserveViewport cleanly without mode/width toggles", () => {
  const agent = {
    label: "supervisor", task_title: null, mission_name: null, session_id: "session_supervisor",
    agent_id: "supervisor", role: "supervisor", role_rank: 0, engine: "claude", live: true,
    execution_id: "exec_1", started_at_ms: T0, ended_at_ms: null, state: "WAITING",
    state_since_ms: T0, attention: false, judged_at_ms: T0, task: null, judgement: null,
    status: { kind: "idle", since_ms: T0 }, delivered_task: null,
    activity: {
      current_tool: null, current_tool_summary: null, jobs: [], last_event_name: null,
      last_event_at_ms: null, turn_open: null, turn_at_ms: null,
      event_count: null, tool_calls: null, executions: null,
    },
  };
  const html = renderAt("zh", AgentDetail, { agent, name: "supervisor", onClose: noop, onOpenTimeline: noop });
  hasAll(html, ["当前屏幕", "判断时"]);
  lacksAll(html, ['data-radio-value="fit"', 'data-radio-value="one-to-one"', "data-detail-observe-mode"]);

  const source = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  hasAll(source, ["matchAgentTerminal", "AgentObserveViewport", 'reason: "terminal_exited"']);
  lacksAll(source, ["data-detail-observe-mode", "widthMode"]);
});

test("LiveBadge displays explicit connecting/reconnecting labels even when known=false and separates judged colsHint", async () => {
  const { LiveBadge } = await import("../src/components/Terminal.tsx");
  const { applyScopedAttachUpdate, makeInitialStreamScope, retryStreamScope, syncStreamScope } =
    await import("../src/components/fleet/AgentDetail.tsx");
  const { IDLE_ATTACH_STATE } = await import("../src/agentAttach.ts");
  const maxAttempts = IDLE_ATTACH_STATE.maxAttempts;
  const liveEv = { kind: "live" as const, reason: "live" as const, canRetry: false, attempt: 0, maxAttempts };
  const exitEv = { kind: "fallback" as const, reason: "terminal_exited" as const, canRetry: false, attempt: 0, maxAttempts };

  hasAll(renderAt("en", LiveBadge, { live: false, known: false, label: "Connecting live…" }), ["Connecting live…"]);
  hasAll(renderAt("en", LiveBadge, { live: false, known: false, label: "Reconnecting…" }), ["Reconnecting…"]);
  hasAll(renderAt("en", LiveBadge, { live: false, known: false }), ["…"]);

  const [scopeA, scopeEmpty] = ["session_supervisor\0orb/t1", "session_supervisor\0"];
  let state = makeInitialStreamScope(scopeA);
  const firstId = state.attachmentId;
  state = applyScopedAttachUpdate(state, firstId, scopeA, liveEv as never);
  assert.equal(state.attach.kind, "live");

  state = syncStreamScope(state, scopeEmpty);
  assert.equal(state.scopeKey, scopeEmpty);
  assert.equal(state.attach.kind, "idle");
  assert.ok(state.attachmentId > firstId);
  assert.equal(applyScopedAttachUpdate(state, firstId, scopeA, exitEv).attach.kind, "idle");

  state = syncStreamScope(state, scopeA);
  const secondId = state.attachmentId;
  assert.ok(secondId > firstId + 1);
  assert.equal(state.attach.kind, "idle");
  state = applyScopedAttachUpdate(state, secondId, scopeA, liveEv as never);
  assert.equal(state.attach.kind, "live");

  const afterStale = applyScopedAttachUpdate(state, firstId, scopeA, exitEv);
  assert.equal(afterStale.attach.kind, "live");
  assert.equal(afterStale.attachmentId, secondId);

  const retried = retryStreamScope(afterStale, scopeA);
  assert.ok(retried.attachmentId > secondId);
  assert.equal(retried.attach.kind, "connecting");
  const afterOld = applyScopedAttachUpdate(retried, secondId, scopeA, exitEv);
  assert.equal(afterOld.attach.kind, "connecting");
  assert.equal(afterOld.attachmentId, retried.attachmentId);

  const detailSrc = readFileSync(new URL("../src/components/fleet/AgentDetail.tsx", import.meta.url), "utf8");
  assert.match(detailSrc, /colsHint=\{live \? \(matchedTerminal\?\.cols \?\? null\) : null\}/);
});

test("FeatureInspector and ActiveSpineView render all 5 FeatureTruth variants and flag unverified_live_drift honestly", async () => {
  const { normalizeFeatureMap } = await import("../src/features.ts");
  const { buildFeatureMindMapTree, buildFileIndex, buildRelationIndex, buildActiveSpineModel } =
    await import("../src/featuresGraph.ts");
  const { FeatureInspector } = await import("../src/components/features/FeatureInspector.tsx");
  const { ActiveSpineView } = await import("../src/components/features/ActiveSpineView.tsx");
  const { RootIntentBar } = await import("../src/components/features/RootIntentBar.tsx");

  const commitA = "a1b2c3d4".repeat(5);
  const proofA = "sha256:" + "9".repeat(64);
  const rootProof = "sha256:" + "f".repeat(64);
  const map = normalizeFeatureMap({
    generated_at_ms: T0,
    missions: [{
      id: 9, text: "Single Truth Smoke",
      intent: [{ id: "intent-live", statement: "Claims of live state derive from objective proof.", examples: ["a chain proof and deploy anchor"], counterexamples: [] }],
      graph: { single_truth_counts: { undefined: 1, unproven: 2, verified: 1, live: 1, unverified_live_drift: 1 }, single_truth_root_proof_hash: rootProof },
      features: [
        { id: "cap-undef", title: "Undefined Cap", kind: "capability", single_truth: { kind: "undefined" } },
        {
          id: "cap-unproven", title: "Unproven Cap", kind: "capability",
          single_truth: {
            kind: "unproven", reason: "waiting on dependency cap-undef",
            missing_children: ["child-a"], unverified_dependencies: ["cap-undef"],
          },
        },
        { id: "cap-verified", title: "Verified Cap", kind: "capability", single_truth: { kind: "verified", commit: commitA, proof_hash: proofA } },
        {
          id: "cap-live", title: "Live Cap", kind: "capability", derives_from: ["intent-live"],
          single_truth: { kind: "live", commit: commitA, proof_hash: proofA, deploy_event: 77 },
          sources: [
            { kind: "link", ref: "link:safe", url: "https://spawn.example/docs", native: false, linked: true },
            { kind: "link", ref: "link:js", url: "javascript:alert(1)", native: false, linked: true },
            { kind: "link", ref: "link:data", url: "data:text/html,hi", native: false, linked: true },
            { kind: "link", ref: "link:proto", url: "//evil.example", native: false, linked: true },
          ],
          objective_rows: [
            { id: 12, title: "Live objective", status: "open", adt_contract: { summary: "One closed enum", types: ["enum Kind"], invariants: ["No duplicate rows"] } },
            { id: 13, title: "Constructor status", status: "constructor" },
            { id: 14, title: "ToString status", status: "toString" },
            { id: 15, title: "Proto status", status: "__proto__" },
          ],
        },
        {
          id: "cap-drift", title: "Drifted Cap", kind: "capability",
          single_truth: {
            kind: "unverified_live_drift", deploy_event: 76,
            reason: "landed task #42 on deploy anchor a1b2c3d4a1b2 lacks cryptographic chain proof",
          },
        },
        { id: "cap-missing-truth", title: "Missing Truth Cap", kind: "capability", live: true, verified: true, chain_verified: true },
      ],
    }],
  });
  const mission = map.missions[0];
  const tree = buildFeatureMindMapTree(mission);
  const fileIndex = buildFileIndex(mission.features);
  const relationIndex = buildRelationIndex(mission.features);
  const inspect = (id: string) =>
    renderAt("en", FeatureInspector, {
      mission, node: tree.nodes[id], tree, fileIndex, relationIndex,
      onSelectNode: noop, onOpenSession: noop, onClose: noop,
    });

  assert.equal(tree.nodes["cap-missing-truth"].feature?.single_truth.kind, "unproven");
  for (const id of ["cap-undef", "cap-unproven", "cap-verified", "cap-live", "cap-drift", "cap-missing-truth"]) {
    hasAll(inspect(id), [`data-single-truth-panel="${tree.nodes[id].feature!.single_truth.kind}"`]);
  }
  const missingHtml = inspect("cap-missing-truth");
  hasAll(missingHtml, ['data-single-truth-panel="unproven"']);
  lacksAll(missingHtml, ['data-single-truth-panel="live"', 'data-single-truth-panel="verified"', 'data-single-truth-panel="unverified_live_drift"']);

  hasAll(inspect("cap-live"), [
    commitA, proofA, "deploy #77", rootProof, "Root intent (Rule ①)", "intent-live",
    "Claims of live state derive from objective proof.", "ADT contract", "One closed enum", "enum Kind", "No duplicate rows",
    "constructor", "toString", "__proto__",
  ]);
  const liveSourceHtml = inspect("cap-live");
  hasAll(liveSourceHtml, ['href="https://spawn.example/docs"', 'target="_blank"', 'rel="noopener noreferrer"', "link safe", "link js"]);
  lacksAll(liveSourceHtml, ['href="javascript:', 'href="data:', 'href="//evil.example']);
  hasAll(renderAt("en", RootIntentBar, {
    intent: mission.intent, features: mission.features,
    selected: { kind: "clause", clause_id: "intent-live" }, onSelect: noop, onFocusCapability: noop,
  }), [
    'data-root-intent="true"', 'data-root-intent-clause="intent-live"',
    "Claims of live state derive from objective proof.", "1 capability · 0 verified · 1 live", 'aria-pressed="true"',
  ]);
  hasAll(inspect("cap-drift"), [
    'data-single-truth-badge="unverified_live_drift"', 'data-drift-warning="true"',
    "Live without proof", "never Live; this is not a runtime failure",
  ]);
  hasAll(renderAt("en", ActiveSpineView, {
    mission, model: buildActiveSpineModel(mission, relationIndex, null),
    selectedNodeId: null, onSelectFeature: noop, onResetFocus: noop, onOpenSession: noop,
  }), ['data-single-truth="unverified_live_drift"', 'data-single-truth="verified"']);
});

test("TruthMiniBar segments keep the canonical live→verified→unproven→drift→undefined order", async () => {
  const { normalizeFeatureMap } = await import("../src/features.ts");
  const { buildFeatureMindMapTree, buildRelationIndex } = await import("../src/featuresGraph.ts");
  const { FeatureMindMap } = await import("../src/components/features/FeatureMindMap.tsx");
  const commit = "a".repeat(40);
  const proof = "sha256:" + "b".repeat(64);
  const map = normalizeFeatureMap({
    generated_at_ms: T0,
    missions: [{
      id: 12, text: "Truth Bar Order",
      features: [
        { id: "cap-undefined", title: "Undefined", kind: "capability", single_truth: { kind: "undefined" } },
        { id: "cap-unproven", title: "Unproven", kind: "capability", single_truth: { kind: "unproven", reason: "pending" } },
        { id: "cap-verified", title: "Verified", kind: "capability", single_truth: { kind: "verified", commit, proof_hash: proof } },
        { id: "cap-live", title: "Live", kind: "capability", single_truth: { kind: "live", commit, proof_hash: proof, deploy_event: 1 } },
        { id: "cap-drift", title: "Drift", kind: "capability", single_truth: { kind: "unverified_live_drift", deploy_event: 2, reason: "no proof" } },
      ],
    }],
  });
  const mission = map.missions[0];
  const tree = buildFeatureMindMapTree(mission);
  const html = renderAt("en", FeatureMindMap, {
    mission, tree, relationIndex: buildRelationIndex(mission.features),
    groupingMode: "auto", onGroupingModeChange: noop, selectedNodeId: null, onSelectNode: noop,
    focusTrigger: 0, fullscreen: false, onToggleFullscreen: noop,
  });
  const ordered = [
    '<span style="[^"]*" class="bg-ok-mark"></span>',
    '<span style="[^"]*" class="bg-info"></span>',
    '<span style="[^"]*" class="bg-wait-mark"></span>',
    '<span style="[^"]*" class="bg-fail-mark"></span>',
    '<span style="[^"]*" class="bg-line-strong"></span>',
  ].join("");
  assert.match(html, new RegExp(ordered), "TruthMiniBar segments must follow canonical display order");
});

test("issue #622: with the live stream up, a board's failed read is that board's alone; the sidebar stays online", async (t) => {
  const { updateSseLinkState, resetLinkHealthForTests } = await import("../src/linkHealth.ts");
  const { LiveStatus } = await import("../src/components/ui.tsx");
  const { Sidebar } = await import("../src/components/Sidebar.tsx");
  const sidebar = (transport: unknown) =>
    renderAt("en", Sidebar, { view: "features", transport, attention: { count: 0, error: null }, onNavigate: noop });

  resetLinkHealthForTests(true);
  updateSseLinkState("connected");
  const board = renderAt("en", LiveStatus, { error: "HTTP 500: Internal Server Error", label: "Updated" });
  hasAll(board, ["Read failed (HTTP 500)"]);
  lacksAll(board, ["Disconnected"]);
  lacksAll(sidebar({ kind: "connected" }), ["Server unreachable"]);
  lacksAll(sidebar({ kind: "probing" }), ["Server unreachable"]);

  t.mock.timers.enable({ apis: ["setTimeout"] });
  updateSseLinkState("reconnecting", "Failed to fetch");
  t.mock.timers.tick(3_000);
  hasAll(renderAt("en", LiveStatus, { error: "Failed to fetch", label: "Updated" }), ["Disconnected"]);
  hasAll(sidebar({ kind: "backoff_reconnecting", attempt: 2, nextRetryAtMs: null, reason: "HTTP 503" }), ["Server unreachable"]);
  resetLinkHealthForTests(true);
});

test("the Master drawer shows its page anchor and a readable transcript state", () => {
  const withCtx = renderAt("en", MasterDrawer, {
    onClose: noop, context: { kind: "mission", id: 7, title: "Wave A1" }, onClearContext: noop,
  });
  hasAll(withCtx, ["Context", "Mission #7 · Wave A1", "Clear context", "Loading the conversation with Master"]);
  lacksAll(withCtx, ["{&quot;"]);
  lacksAll(renderAt("en", MasterDrawer, { onClose: noop }), ["Clear context"]);
  hasAll(renderAt("zh", MasterDrawer, {
    onClose: noop, context: { kind: "feature", id: "cap-web-dashboard", title: "Dashboard" },
  }), ["上下文", "功能 · cap-web-dashboard · Dashboard"]);
  i18n.setLocale("en");
});

test("#738 Automation, Settings, NewChatDialog and ProjectContextBar honour read-only gating and project policy", () => {
  const mission = {
    ...missionFixture(6, [missionTaskFixture(16, "delivered", [["assigned", 0], ["delivered", 1]])]),
    budget: { minutes: 45, tool_calls: 120 }, hold: null, halt: null, paused: null,
    objectives: { resident: "supply", backlog: "supply" },
  };
  const missionsPoll = { data: { generated_at_ms: T0, missions: [mission], residents: [], holds: [] }, error: null, checkedAt: T0 };
  const homePoll = { data: null, error: null, checkedAt: null };

  hasAll(renderAt("zh", AutomationView, { missions: missionsPoll, home: homePoll, readOnly: false, onNavigateHash: noop }), [
    "任务线", "最近运行记录", "调用链", "评级", "暂停",
  ]);
  lacksAll(renderAt("zh", AutomationView, { missions: missionsPoll, home: homePoll, readOnly: true, onNavigateHash: noop }), [
    "暂停", "问主控",
  ]);
  hasAll(renderAt("zh", SettingsView, {
    missions: missionsPoll,
    authSession: { authenticated: true, principal: "viewer", role: "viewer", can_mutate: false, persistent: false, expires_at_ms: null, cookie_bound: false, device: null },
    readOnly: true, onOpenDevices: noop, onNavigateHash: noop,
  }), ["只读访客", "Supply PA"]);

  const chatBase = { missions: [mission], initialMissionId: 6, catalog: null, onClose: noop };
  const chatOp = renderAt("zh", NewChatDialog, { ...chatBase, role: { kind: "operator" } });
  hasAll(chatOp, ["已默认继承", 'data-testid="new-chat-delivery"', 'data-testid="new-chat-submit"']);
  lacksAll(chatOp, ['data-testid="toggle-policy-override"', "可用路由预设"]);

  const chatRo = renderAt("zh", NewChatDialog, { ...chatBase, role: { kind: "viewer", expiresAtMs: T0 + 60_000 } });
  hasAll(chatRo, ["已默认继承"]);
  lacksAll(chatRo, ['data-testid="new-chat-delivery"', 'data-testid="toggle-policy-override"', 'data-testid="new-chat-submit"']);

  hasAll(renderAt("zh", ProjectContextBar, {
    context: { missionId: 6, taskId: 16, from: "#/missions?mission=6&task=16" },
    missions: [mission], onNavigateHash: noop,
  }), ["返回项目：Supply PA"]);
  i18n.setLocale("en");
});

test("NewChatDialog preserves null initialMissionId instead of defaulting to first closed mission", () => {
  const closed10 = { ...missionFixture(10, []), state: "closed" };
  const open4 = { ...missionFixture(4, []), state: "open" };
  const open5 = { ...missionFixture(5, []), state: "open" };
  const list = [closed10, open4, open5];

  const noneHtml = renderAt("zh", NewChatDialog, {
    missions: list,
    initialMissionId: null,
    catalog: null,
    role: { kind: "operator" },
    onClose: noop,
  });
  hasAll(noneHtml, ['<option value="" selected="">未绑定项目（使用全局默认策略）</option>']);
  lacksAll(noneHtml, ['<option value="10" selected="">']);

  const pickedHtml = renderAt("zh", NewChatDialog, {
    missions: list,
    initialMissionId: 4,
    catalog: null,
    role: { kind: "operator" },
    onClose: noop,
  });
  hasAll(pickedHtml, ['<option value="4" selected="">']);
  i18n.setLocale("en");
});

test("SwarmOverview renders anonymized production dirty payloads across all 3 engines and states without leaks", () => {
  const mkNode = (
    name: string,
    state: "live" | "lost",
    cores: number,
    guardian: AnyProps | null,
  ): AnyProps => ({
    name,
    state,
    arch: "arm64",
    os: "linux",
    labels: [],
    cores,
    cpu_limit: null,
    mem_bytes: null,
    mem_available_bytes: null,
    mem_used_bytes: null,
    mem_used_pct: null,
    disk_total_bytes: null,
    disk_free_bytes: null,
    load1: null,
    cpu_pct: null,
    tmpfs_free_mb: null,
    tmpfs_total_mb: null,
    gpu: null,
    sampled_ms: T0,
    lost_since_ms: state === "lost" ? T0 - 60_000 : null,
    transport: "tcp",
    mode: "direct",
    via: [],
    power: null,
    low_battery_drain: false,
    effective_drained: false,
    schedulable: state === "live",
    build_sha: null,
    node_version: "0.1.32",
    rollout: null,
    guardian,
  });

  const nodes = [
    mkNode("orb", "live", 16, {
      enabled: true,
      state: "idle",
      live: true,
      agent_id: "agent_guardian_orb",
      session_id: "session_guardian_orb",
      terminal: "orb/t3v",
      terminal_local: "t3v",
      engine: "claude",
      model: null,
      pid: 1001,
      restarts: 0,
      last_error: null,
      activity: "已做：ack 1124 done。无 mutation。",
      screen_preview: [
        "已做：ack 1124 done。无 mutation。",
        "Cogitated for 5s",
        "code.claude.com/changelog",
      ],
      updated_at_ms: T0,
      source: "heartbeat",
    }),
    mkNode("mac24", "live", 12, {
      enabled: true,
      state: "running",
      live: true,
      agent_id: "agent_guardian_mac24",
      session_id: "session_guardian_mac24",
      terminal: "mac24/t8m",
      terminal_local: "t8m",
      engine: "agy",
      model: null,
      pid: 1002,
      restarts: 0,
      last_error: null,
      activity: "rg -n foo src/",
      screen_preview: [
        "code.claude.com/changelog",
        "Sautéed for 2s",
        "rg -n foo src/",
      ],
      updated_at_ms: T0,
      source: "heartbeat",
    }),
    mkNode("n199", "live", 64, {
      enabled: true,
      state: "recovering",
      live: true,
      agent_id: "agent_guardian_n199",
      session_id: "session_guardian_n199",
      terminal: "n199/t20",
      terminal_local: "t20",
      engine: "codex",
      model: null,
      pid: 1003,
      restarts: 2,
      last_error: null,
      activity: "Allow bash tool? [y/n]",
      screen_preview: ["Sautéed for 2s", "Allow bash tool? [y/n]"],
      updated_at_ms: T0,
      source: "heartbeat",
    }),
    mkNode("n252", "lost", 32, {
      enabled: true,
      state: "offline",
      live: false,
      agent_id: "agent_guardian_n252",
      session_id: "session_guardian_n252",
      terminal: null,
      terminal_local: null,
      engine: "claude",
      model: null,
      pid: null,
      restarts: 0,
      last_error: null,
      activity: "code.claude.com/changelog",
      screen_preview: ["ack 1124 done", "无 mutation"],
      updated_at_ms: T0 - 120_000,
      source: "heartbeat",
    }),
  ];

  const mkRosterAgent = (o: AnyProps): AnyProps => ({
    agent: {
      agent_id: o.agent_id,
      session_id: o.session_id,
      role: o.role,
      live: o.live ?? true,
      node: o.node,
      engine: o.engine,
      terminal: o.terminal,
      current_activity: o.current_activity,
      screen_preview: o.screen_preview,
      status: o.status,
      activity: { last_event_at_ms: T0, current_tool: null, current_tool_summary: null, jobs: [] },
      ...o.extra,
    },
    terminal: o.terminalObj ?? null,
  });

  const roster = {
    agents: [
      mkRosterAgent({
        agent_id: "agent_supervisor",
        session_id: "session_supervisor",
        role: "supervisor",
        node: "orb",
        engine: "claude",
        terminal: "orb/t31",
        current_activity: "claude: running cargo test",
        screen_preview: ["claude: running cargo test", "Cogitated for 5s", "git status"],
        status: { kind: "working", since_ms: T0 - 5_000 },
      }),
      mkRosterAgent({
        agent_id: "agent_worker_agy_1",
        session_id: "session_worker_agy_1",
        role: "worker",
        node: "mac24",
        engine: "agy",
        terminal: "mac24/t9a",
        current_activity: "tool:bash",
        screen_preview: ["tool:bash", "git status", "Sautéed for 2s"],
        status: { kind: "working", since_ms: T0 - 10_000 },
      }),
      mkRosterAgent({
        agent_id: "agent_worker_codex_attn",
        session_id: "session_worker_codex_attn",
        role: "worker",
        node: "n199",
        engine: "codex",
        terminal: null,
        current_activity: "Waiting for permission to run command",
        screen_preview: ["code.claude.com/changelog", "Do you want to proceed? [y/n]"],
        status: { kind: "needs_owner", ask: { what: "permission" }, since_ms: T0 - 2_000 },
      }),
      mkRosterAgent({
        agent_id: "agent_worker_idle_1",
        session_id: "session_worker_idle_1",
        role: "resident",
        node: "orb",
        engine: "codex",
        terminal: null,
        current_activity: "ack 1124 done",
        screen_preview: ["无 mutation", "Cogitated for 5s"],
        status: { kind: "idle", since_ms: T0 - 30_000 },
      }),
      mkRosterAgent({
        agent_id: "agent_worker_offline_1",
        session_id: "session_worker_offline_1",
        role: "worker",
        node: "n252",
        engine: "agy",
        live: false,
        terminal: null,
        current_activity: "Sautéed for 2s",
        screen_preview: ["code.claude.com/changelog", "ack 1124 done"],
        status: { kind: "unreachable", since_ms: T0 - 60_000 },
      }),
    ],
    terminals: [],
    agentsRead: { kind: "read" as const },
    exitedHidden: 0,
  };

  const baseProps: AnyProps = {
    isReadOnly: false,
    nodes,
    roster,
    rawAgents: [],
    terminalsRead: { kind: "read" as const },
    statusFilter: "all",
    onStatusFilterChange: noop,
    nodeFilter: "all",
    onNodeFilterChange: noop,
    densityMode: "auto",
    onDensityModeChange: noop,
    query: "",
    onQueryChange: noop,
    showExternal: false,
    onShowExternalChange: noop,
    showExited: false,
    onShowExitedChange: noop,
    summoningNode: null,
    summonError: null,
    onDismissSummonError: noop,
    onSummonGuardian: noop,
    onSelectTerminal: noop,
    onOpenAgent: noop,
  };

  const bannedInHtml = [
    "MiniMonitor",
    "ack 1124",
    "mutation",
    "code.claude.com",
    "changelog",
    "Cogitated",
    "Sautéed",
    "<pre",
    "xterm",
  ] as const;
  const bannedBarePanes = ["t3v", "t8m", "t20", "t31"] as const;

  for (const locale of ["zh", "en"] as const) {
    for (const densityMode of ["auto", "compact"] as const) {
      for (const statusFilter of ["all", "working", "attention", "idle", "error"] as const) {
        const html = renderAt(locale, SwarmOverview, { ...baseProps, locale, densityMode, statusFilter });
        lacksAll(html, bannedInHtml);
        const visibleText = html.replace(/<[^>]+>/g, " ");
        lacksAll(visibleText, bannedBarePanes);
        if (statusFilter === "all") {
          hasAll(visibleText, ["Claude", "Antigravity", "Codex"]);
        }
      }
    }
  }
  i18n.setLocale("en");
});

test("UpgradeNotices NoticeBanner aligns icon and text vertically with zero conflicting Tailwind utilities", () => {
  const upgradeHome = {
    generated_at_ms: T0,
    agents: { running: 0, items: [] },
    missions: { tasks: { in_flight: 0 } },
    cluster: { nodes: [] },
    upgrade: {
      server_build_sha: null,
      nodes: [],
      last: {
        kind: "committed",
        update_id: "upd-20261215T154611Z-4d5d7c3c",
        version: "v0.1.1589-89e457df",
        at_ms: Date.now() - 10_000,
      },
    },
  };
  const html = renderAt("zh", UpgradeNotices, { home: upgradeHome });
  hasAll(html, [
    'data-testid="upgrade-notice-committed"',
    "已成功升级至 v0.1.1589-89e457df。",
    'title="upd-20261215T154611Z-4d5d7c3c"',
    "items-center",
  ]);
  lacksAll(html, ["items-start", "mt-0.5"]);
  const visibleText = html.replace(/<[^>]+>/g, " ");
  lacksAll(visibleText, ["upd-20261215T154611Z-4d5d7c3c"]);
  i18n.setLocale("en");
});

test("InboxView localizes human message delivery notice in zh without raw engine logs and offers acknowledgment in the dock only", () => {
  const humanMsgKnow = {
    key: "attention:human-42:session_resident_ops",
    tone: "know",
    since_ms: T0 - 60_000,
    session_id: "session_resident_ops",
    agent_id: "agent_resident_ops",
    subject: {
      kind: "escalation",
      why: "human message",
      line: "a human's message could not be delivered (waiting input expired before pane became ready (attempt 16, state Drafted)): 检查部署状态",
      label: "resident ops · idle",
    },
    capability: { kind: "info_only" },
    attention: { kind: "active" },
  };
  const zh = renderAt("zh", InboxView, {
    items: [humanMsgKnow],
    actCount: 0,
    error: null,
    onOpenAgent: noop,
  });
  hasAll(zh, [
    "消息投递通知",
    "常驻 ops · 空闲",
    "上次发送给该代理的消息因终端未就绪未能送达：检查部署状态",
    'data-triage-settle="attention:human-42:session_resident_ops"',
    "知道了",
  ]);
  lacksAll(zh, [
    "data-card-settle",
    "waiting input expired before pane became ready",
    "attempt 16",
    "state Drafted",
    "human message",
    "resident ops · idle",
  ]);

  // Read-only mode hides card and dock settle controls.
  const zhRo = renderAt("zh", InboxView, {
    items: [humanMsgKnow],
    actCount: 0,
    error: null,
    readOnly: true,
    onOpenAgent: noop,
  });
  lacksAll(zhRo, ["data-card-settle", "data-triage-settle", "data-triage-snooze"]);
  i18n.setLocale("en");
});

test("InboxView hides InboxKeyHint on mobile/touch viewports and localizes mission halt reasons in zh", () => {
  const haltedItem = {
    key: "mission:halted:1",
    tone: "act",
    since_ms: T0 - 60_000,
    session_id: null,
    agent_id: null,
    subject: {
      kind: "mission_halted",
      mission_id: 1,
      mission_name: "rsi",
      reason: "3 gate aborts in a row",
      gone: [],
    },
    capability: { kind: "resume_mission", mission: 1, halt: 42 },
    attention: { kind: "active" },
  };
  const rejectedItem = {
    ...haltedItem,
    key: "mission:halted:2",
    subject: {
      kind: "mission_halted",
      mission_id: 2,
      mission_name: "core",
      reason: "4 rejections in a row",
      gone: [],
    },
  };
  const customItem = {
    ...haltedItem,
    key: "mission:halted:3",
    subject: {
      kind: "mission_halted",
      mission_id: 3,
      mission_name: "custom",
      reason: "owner requested pause",
      gone: [],
    },
  };

  const zh = renderAt("zh", InboxView, {
    items: [haltedItem, rejectedItem, customItem],
    actCount: 3,
    error: null,
    onOpenAgent: noop,
  });
  hasAll(zh, [
    "hidden shrink-0 border-t border-surface-border px-3 py-2 md:flex pointer-coarse:hidden",
    "data-triage-hint",
    "恢复运行", "暂停并搁置", "交主控排查", "3 项决策",
    "门禁连续 3 次异常中止",
    "门禁连续 4 次未通过",
    "owner requested pause",
  ]);
  lacksAll(zh, ["data-triage-settle", "3 gate aborts in a row", "4 rejections in a row"]);

  const en = renderAt("en", InboxView, {
    items: [haltedItem, rejectedItem],
    actCount: 2,
    error: null,
    onOpenAgent: noop,
  });
  hasAll(en, ["3 gate aborts in a row", "4 rejections in a row"]);
  lacksAll(en, ["门禁连续"]);
  i18n.setLocale("en");
});

test("ProjectResidentsBand humanizes canonical session_resident_rsi ids and preserves data-resident-session", async () => {
  const { ProjectResidentsBand, humanizeResidentSession } = await import(
    "../src/components/agents/ProjectResidentsBand.tsx"
  );
  assert.equal(humanizeResidentSession("session_resident_rsi", "rsi", "zh"), null);
  assert.equal(humanizeResidentSession("  session_resident_rsi  ", "rsi", "en"), null);
  assert.equal(humanizeResidentSession("", "rsi", "zh"), null);
  assert.equal(humanizeResidentSession("session_rsi", "rsi", "zh"), null);
  assert.equal(
    humanizeResidentSession("session_resident_custom_alpha", "rsi", "zh"),
    "专属会话 · custom alpha",
  );
  assert.equal(
    humanizeResidentSession("session_resident_custom_alpha", "rsi", "en"),
    "Session · custom alpha",
  );

  const residents = [
    { name: "rsi", state: "approved", session_id: "session_resident_rsi" },
    { name: "ops", state: "approved", session_id: "session_resident_ops" },
  ];
  const unboundHtml = renderToStaticMarkup(
    React.createElement(ProjectResidentsBand, {
      locale: "zh",
      residents,
      missions: [],
      liveResidents: [],
      nodes: [],
      query: "",
      onOpenAgent: noop,
    }),
  );
  hasAll(unboundHtml, ['data-resident-session="session_resident_rsi"', "专属常驻会话 · 待绑定项目"]);
  lacksAll(unboundHtml, [">session_resident_rsi<"]);

  const boundHtml = renderToStaticMarkup(
    React.createElement(ProjectResidentsBand, {
      locale: "zh",
      residents,
      missions: [
        { id: 7, state: "active", text: "# RSI Self-Improvement\nKeep shipping.", objectives: { resident: "rsi" } },
      ],
      liveResidents: [],
      nodes: [],
      query: "",
      onOpenAgent: noop,
    }),
  );
  hasAll(boundHtml, ['data-resident-session="session_resident_rsi"']);
  lacksAll(boundHtml, [">session_resident_rsi<", "专属常驻会话 · 待绑定项目"]);
});

test("MissionCompletionCard, AgentsNowCard, RootIntentBar, and FeatureMindMap render partitioned models cleanly", async () => {
  const { MissionCompletionCard, AgentsNowCard } = await import("../src/components/home/Home.tsx");
  const { RootIntentBar } = await import("../src/components/features/RootIntentBar.tsx");
  const { FeatureMindMap } = await import("../src/components/features/FeatureMindMap.tsx");
  const { normalizeFeatureMap } = await import("../src/features.ts");
  const { buildFeatureMindMapTree, buildRelationIndex } = await import("../src/featuresGraph.ts");

  const missionsModel = {
    active: 1, halted: 0, paused: 1, idle: 1, completed: 2, total: 3,
    tasks: { total: 5, completed: 2, in_flight: 3, blocked: 0, landed_today: 1, completion_pct: 40 },
    items: [
      {
        id: 1, name: "Core", status: { kind: "active" as const },
        total_tasks: 5, completed_tasks: 2, in_flight_tasks: 3, blocked_tasks: 0, completion_pct: 40, landed_today: 1,
        in_flight: [
          { task_id: 11, title: "Sync index", state_label: "running", since_ms: T0, conflicts: 0, earlier_conflicts: 0 },
          { task_id: 12, title: "Sync index", state_label: "running", since_ms: T0 - 5000, conflicts: 0, earlier_conflicts: 0 },
          { task_id: 13, title: "Ship UI", state_label: "in review", since_ms: T0, conflicts: 0, earlier_conflicts: 0 },
        ],
        last_rejection: null,
      },
      {
        id: 2, name: "PausedOne", status: { kind: "paused" as const, reason: null },
        total_tasks: 0, completed_tasks: 0, in_flight_tasks: 0, blocked_tasks: 0, completion_pct: null, landed_today: 0,
        in_flight: [], last_rejection: null,
      },
    ],
  };
  const mcHtml = renderAt("en", MissionCompletionCard, { model: missionsModel, onShowMissions: noop });
  hasAll(mcHtml, ['data-testid="home-ready-deliverables"', "1 ready to verify", "T13", "×2", "T11·T12", "Idle: #2 PausedOne (paused)", "2 closed"]);

  const agentsModel = {
    running: 1, queued: 0, idle: 1, waiting_human: 0, unreachable: 1, total: 3,
    items: [
      {
        session_id: "s-sup", agent_id: "agent_supervisor", role: { kind: "supervisor" as const },
        bucket: "running" as const, since_ms: T0, task: null, doing: { kind: "status" as const }, label: "sup", remote: null,
      },
      {
        session_id: "s-w1", agent_id: "agent_w1", role: { kind: "worker" as const },
        bucket: "running" as const, since_ms: T0,
        task: { mission_id: 1, mission_name: "Core", task_id: 11, title: "Sync index", state_label: "running" },
        doing: { kind: "tool" as const, tool: "bash", summary: "cargo" }, label: null,
        remote: { job_id: "j1", node: "n252", engine: "codex", model: "m1", task_id: 11, mission_id: 1, resident_name: null, since_ms: T0, state: "leased" },
      },
      {
        session_id: "s-idle", agent_id: "agent_idle", role: { kind: "resident" as const, name: "ops" },
        bucket: "idle" as const, since_ms: T0, task: null, doing: { kind: "status" as const }, label: null, remote: null,
      },
      {
        session_id: "s-lost", agent_id: "agent_lost", role: { kind: "worker" as const },
        bucket: "unreachable" as const, since_ms: T0, task: null, doing: { kind: "status" as const }, label: null, remote: null,
      },
    ],
  };
  const agHtml = renderAt("en", AgentsNowCard, { model: agentsModel, excludeSessionId: "s-sup", onOpenAgent: noop });
  hasAll(agHtml, ["worker · Core T11", "n252 · codex/m1", "Idle: ", "resident · ops", "Unreachable: ", "agent_lost"]);
  lacksAll(agHtml, ["agent_supervisor", 'data-testid="agents-node-breakdown"']);

  const { ClusterNodesStrip } = await import("../src/components/home/Home.tsx");
  const cnHtml = renderAt("en", ClusterNodesStrip, {
    cluster: {
      topology: { kind: "cluster", control_plane_online: true, workers_online: 2, workers_degraded: 0, workers_offline: 0, total_nodes: 3 },
      nodes: [
        { name: "control-plane", kind: "control_plane", state: "live", last_seen_ms: T0, always_on: true },
        { name: "n252", kind: "worker", state: "live", last_seen_ms: T0, always_on: true, slots: { agent_used: 6, agent_total: 80, gate_used: 4, gate_total: 24 } },
        { name: "n199", kind: "worker", state: "live", last_seen_ms: T0, always_on: true, slots: { agent_used: 4, agent_total: 48, gate_used: 2, gate_total: 12 } },
      ],
    },
    onShowHardware: noop,
  });
  hasAll(cnHtml, ['data-testid="cluster-slots-total"', "Agent 10/128 · Gate 6/36", 'data-testid="node-slots"', "Agent 6/80 · Gate 4/24", "Agent 4/48 · Gate 2/12"]);

  const manyItems = Array.from({ length: 30 }, (_, idx) => ({
    session_id: `s-hi-${idx}`, agent_id: `agent_hi_${idx}`, role: { kind: "worker" as const },
    bucket: idx === 0 ? ("waiting_human" as const) : ("running" as const), since_ms: T0, task: null, doing: { kind: "status" as const }, label: `task ${idx}`,
    remote: { job_id: `j-${idx}`, node: idx < 20 ? "n252" : "n199", engine: idx < 18 ? "claude" : "agy", model: null, task_id: null, mission_id: null, resident_name: null, since_ms: T0, state: "leased" },
  }));
  const manyAgHtml = renderAt("en", AgentsNowCard, {
    model: { running: 29, queued: 0, idle: 0, waiting_human: 1, unreachable: 0, total: 30, items: manyItems },
    onOpenAgent: noop,
  });
  hasAll(manyAgHtml, ['data-testid="agents-cell-matrix"', 'data-cell-tier="small"', "n252", "n199"]);
  lacksAll(manyAgHtml, ["Show ", "more active"]);
  const ovMissionHtml = renderAt("en", MissionCompletionCard, {
    model: {
      ...missionsModel,
      items: [{
        ...missionsModel.items[0],
        in_flight: Array.from({ length: 8 }, (_, i) => ({ task_id: 20 + i, title: `Task ${i}`, state_label: "in work", since_ms: T0, conflicts: 0, earlier_conflicts: 0 })),
      }],
    },
    onShowMissions: noop,
  });
  hasAll(ovMissionHtml, ['data-testid="mission-overflow-cells"', "T25", "T26", "T27"]);
  lacksAll(ovMissionHtml, ["more in flight"]);

  const map = normalizeFeatureMap({
    generated_at_ms: T0,
    missions: [{
      id: 4, text: "Perf Map",
      intent: [
        { id: "c1", statement: "Clause One", examples: [], counterexamples: [] },
        { id: "c2", statement: "Clause Two", examples: [], counterexamples: [] },
      ],
      graph: { single_truth_counts: { undefined: 0, unproven: 1, verified: 1, live: 1, unverified_live_drift: 0 } },
      features: [
        { id: "f1", title: "Alpha", kind: "capability", derives_from: ["c1", "c2"], single_truth: { kind: "live", commit: "aaaa1111", proof_hash: "sha256:1", deploy_event: 5 }, relations: [{ kind: "depends_on", target: "f2" }] },
        { id: "f2", title: "Beta", kind: "capability", derives_from: ["c1"], single_truth: { kind: "verified", commit: "bbbb2222", proof_hash: "sha256:2" } },
        { id: "f3", title: "Gamma", kind: "capability", derives_from: ["c2"], single_truth: { kind: "unproven", reason: "missing proof" } },
      ],
    }],
  });
  const mission = map.missions[0];
  const barHtml = renderAt("en", RootIntentBar, {
    inDrawer: true, intent: mission.intent, features: mission.features,
    selected: { kind: "all" }, onSelect: noop, onFocusCapability: noop,
  });
  hasAll(barHtml, ["2 capabilities · 1 verified · 1 live", "2 capabilities · 0 verified · 1 live"]);

  const tree = buildFeatureMindMapTree(mission);
  const relationIndex = buildRelationIndex(mission.features);
  const mmHtml = renderAt("en", FeatureMindMap, {
    mission, tree, relationIndex, groupingMode: "auto", onGroupingModeChange: noop,
    selectedNodeId: "f1", onSelectNode: noop, focusTrigger: 0, fullscreen: false, onToggleFullscreen: noop,
  });
  hasAll(mmHtml, ['data-mindmap-root="true"', 'data-single-truth="live"', 'data-single-truth="verified"', 'data-mindmap-focus-summary="true"', "1 out · 0 in"]);
});

test("T3 panel, fleet decisions and UI labels ignore Object.prototype keys", async () => {
  const [{ serializeQuestionAnswers, localizeT3Mode, localizeT3Status }, { FleetDecisions }, { verdictLabel, taskStateLabel }] = await Promise.all([import("../src/components/agents/T3ThreadPanel.tsx"), import("../src/components/scorecard/FleetDecisions.tsx"), import("../src/components/ui.tsx")]);
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    const question = { id: key, header: "Q", question: "Q", multi_select: false, options: [], allow_custom_answer: true };
    assert.deepEqual(serializeQuestionAnswers([question] as never, {}, false), {}); const answers = serializeQuestionAnswers([question] as never, { [key]: { selected: [], customText: "yes" } }, false);
    assert.equal(Object.hasOwn(answers, key) && answers[key] === "yes", true);
    assert.equal(localizeT3Mode(key, "en") === key && localizeT3Status(key, "zh") === key && verdictLabel(key, "en") === key && taskStateLabel(key, "zh") === key, true);
    const decisions = {
      judgements: { window: key, total: 0, rules: 0, jev: 0, other: 0, jevShare: null, unavailable: 0, disagreed: 0, jevP50Ms: null },
      ladder: { window: key, counts: { rules: 0, model: 0, dispatcher: 0, supervisor: 0, human: 0, liveness: 0 }, extra: [], total: 0, humanPerAgentHour: 0, agentHours: 1, failuresPerHour: 0 },
      interventionsByKind: JSON.parse(`{"${key}":1}`),
      idleHoursByMission: [{ mission: 1, text: "M", hours: 2, idleHours: 1, pausedHours: 0, idle: false, ownerWork: false }],
    };
    const html = renderAt("zh", FleetDecisions, { decisions, mission: null });
    hasAll(html, [key]); assert.equal(html.includes("function"), false);
  }
});

test("EvaluatorOverview splits cleanly across rsi, models and replay tabs", async () => {
  const [{ EvaluatorOverview, EvaluatorStatusHeader }, { normalizeGrading }, summary] = await Promise.all([
    import("../src/components/grading/EvaluatorOverview.tsx"),
    import("../src/grading.ts"),
    import("../src/evaluatorSummary.ts"),
  ]);
  const baseEval = {
    system_score: { overall_score: 84, grade: "healthy", clean_pass_score: 88, interactive_sla_score: 66, evidence_coverage_score: 40, pool_readiness_score: 100 },
    rsi_diagnostics: [
      { id: "d1", severity: "high", category: "low_clean_pass", blame_bucket: "model_capability_or_speed", target: "preset-slow", expected_score_gain: 9, finding: "CleanPass low", recommended_action: "Disable slow preset or route async", rsi_command: "spawn grade disable preset-slow" },
    ],
    missions_summary: [
      { mission_id: 1, repo: "spawn.git", landed: 12, first_pass_bps: 7500, gate_wait_p50: 18.5, active_tasks: 3 },
      { mission_id: 2, repo: "game-10001.git", landed: 4, first_pass_bps: 10000, gate_wait_p50: 9, active_tasks: 1 },
    ],
    pillars: {
      rsi_mode: "floor_raising", weakest_pillar: "stability",
      performance: { score: 82, samples: 20, total_p50_secs: 100, total_p90_secs: 160, dominant_stage: "exec", dominant_share_pct: 70, waterfall: { queue: { p50_secs: 5, p90_secs: 10 }, prep: { p50_secs: 10, p90_secs: 15 }, exec: { p50_secs: 70, p90_secs: 110 }, verify: { p50_secs: 15, p90_secs: 25 } } },
      stability: { score: 55, clean_first_pass_pct: 62, infra_friction_tax_bps: 1200, friction_incidents_24h: 4, healthy_nodes: 3, total_nodes: 4, active_host_fault_strikes: 1, drifted_presets: 1 },
      resource: { score: 76, goodput_pct: 78, l3_overspend_pct: 5, fleet_cpu_pct: 40, fleet_mem_used_pct: 50, local_quotas: [], quota_headroom_pct: 60, near_expiry_unused_buckets: 0 },
    },
    proof_chain: { cairn_verified_ok: true, cairn_kernels_verified: 14, cairn_kernels_total: 14, main_green_ratio_bps: 9800, gate_verdicts_total: 50, main_red_gate_events: 1, baseline_ttl_state: "fresh" },
  };
  const emptyCat = normalizeGrading({ presets: [], evaluation: { system_score: baseEval.system_score } });
  lacksAll(renderAt("en", EvaluatorOverview, { catalog: emptyCat, tab: "replay" }), ['data-testid="evaluator-missions-summary"']);

  const cat = normalizeGrading({ presets: [], evaluation: baseEval });
  assert.ok(cat);
  const dims = summary.evaluatorDimensions(cat);
  assert.equal(dims.length, 5);
  assert.equal(dims.find((d) => d.id === "stability")?.status, "risk");
  assert.equal(dims.find((d) => d.id === "sla")?.status, "watch");
  assert.equal(dims.find((d) => d.id === "clean_pass")?.status, "healthy");
  const bareDims = summary.evaluatorDimensions(emptyCat);
  assert.equal(bareDims.find((d) => d.id === "clean_pass")?.score, 88);
  assert.equal(bareDims.find((d) => d.id === "stability")?.status, "unknown");

  const brief = summary.buildEvaluatorBrief(cat);
  assert.equal(brief.highCount, 1);
  assert.ok(brief.bodyEn.includes("preset-slow") && brief.bodyEn.includes("stability"), brief.bodyEn);

  const headerEn = renderAt("en", EvaluatorStatusHeader, { catalog: cat });
  hasAll(headerEn, [
    'data-testid="evaluator-status-header"',
    'data-testid="evaluator-brief"',
    'data-dimension="clean_pass"', 'data-dimension="sla"', 'data-dimension="evidence"', 'data-dimension="stability"', 'data-dimension="resource"',
    "5-Dimension Status &amp; Evaluator Brief",
    "preset-slow",
  ]);
  lacksAll(headerEn, ['text-title-lg']); // overall_score is demoted out of the header hero

  const coldHeaderZh = renderAt("zh", EvaluatorStatusHeader, {
    catalog: normalizeGrading({ presets: [], evaluation: { system_score: { overall_score: 30, grade: "cold_start", clean_pass_score: null, interactive_sla_score: 0, evidence_coverage_score: 20, pool_readiness_score: 50 } } }),
  });
  hasAll(coldHeaderZh, ["五维状态与评估简报", "冷启动积累中", "待积累", "—"]);

  const rsiHtml = renderAt("zh", EvaluatorOverview, { catalog: cat, tab: "rsi" });
  hasAll(rsiHtml, ["RSI 自进化诊断清单", "preset-slow", 'data-testid="evaluator-proof-chain"', "三柱白盒系统评估"]);
  lacksAll(rsiHtml, ['data-testid="evaluator-missions-summary"', "Model × Harness 实测排行榜", "场景路由速查矩阵"]);

  const modelsHtml = renderAt("en", EvaluatorOverview, { catalog: cat, tab: "models" });
  hasAll(modelsHtml, ["Scenario Routing Matrix", "Model × Harness Leaderboard"]);
  lacksAll(modelsHtml, ["RSI Upgrade Signals", 'data-testid="evaluator-missions-summary"', 'data-testid="evaluator-proof-chain"']);

  const replayHtml = renderAt("en", EvaluatorOverview, { catalog: cat, tab: "replay" });
  hasAll(replayHtml, [
    'data-testid="evaluator-missions-summary"',
    "Per-Mission Breakdown",
    "spawn.git",
    "game-10001.git",
    "75.0%",
    "18.5s",
  ]);
  lacksAll(replayHtml, ["RSI Upgrade Signals", "Model × Harness Leaderboard", "5-Dimension Status"]);
  hasAll(renderAt("zh", EvaluatorOverview, { catalog: cat, tab: "replay" }), ['data-testid="evaluator-missions-summary"', "多项目白盒对比", "spawn.git"]);
});


test("Sidebar keeps five primary entries while preserving legacy 对话 / 自动化 quick-nav targets", async () => {
  const { Sidebar, MobileNav } = await import("../src/components/Sidebar.tsx");
  const noopNav = (_v: unknown) => {};
  const baseProps = { transport: { kind: "connected" }, attention: { count: 0, error: null }, onNavigate: noopNav };
  const buttonHtml = (html: string) => {
    const nav = /<nav\b[^>]*>[\s\S]*?<\/nav>/.exec(html)?.[0] ?? "";
    return (nav.match(/<button\b[^>]*>[\s\S]*?<\/button>/g) ?? []).map((b) => ({
      current: b.includes('aria-current="page"'),
      text: b.replace(/<button\b[^>]*>/, "").replace(/<\/button>/, "").replace(/<[^>]+>/g, "").trim(),
    }));
  };

  const routeChecks = [
    ["fleet", "首页"],
    ["missions", "项目"],
    ["agents", "对话"],
    ["automation", "自动化"],
    ["settings", "设置"],
  ] as const;

  for (const [view, label] of routeChecks) {
    const html = renderAt("zh", Sidebar, { ...baseProps, view });
    const buttons = buttonHtml(html);
    assert.deepEqual(buttons.map((b) => b.text), ["首页", "项目", "对话", "观测", "设置", "自动化"]);
    const current = buttons.filter((b) => b.current);
    assert.deepEqual(current.map((b) => b.text), [label], `aria-current for ${view}`);
    const mHtml = renderAt("zh", MobileNav, { ...baseProps, view });
    assert.ok(mHtml.includes(`">${label}</span>`), `mobile header shows ${label} for ${view}`);
  }

  const enHtml = renderAt("en", Sidebar, { ...baseProps, view: "fleet" });
  assert.deepEqual(buttonHtml(enHtml).map((b) => b.text), ["Home", "Projects", "Agents", "Observe", "Settings", "Automation"]);
});
