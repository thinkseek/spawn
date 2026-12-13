// Home's read model as the page reads it (web/src/homeModel.ts): the strict
// reader of `GET /api/home` and the words of each closed state. The figures
// are the server's (crates/spawn-cli/src/serve/home/tests.rs); here only
// that the page reads them as sent and says each one.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import {
  HomeSchemaError,
  actionDestination,
  bucketWords,
  clusterWords,
  copyFreshness,
  doingText,
  homeAgentName,
  nodeAvailability,
  normalizeHome,
  reasonTone,
  reasonWords,
  subjectWords,
  supervisorBadge,
  supervisorLine,
  type HealthReason,
  type HomeActionItem,
  type SupervisorState,
} from "../src/homeModel.ts";

const NOW = 1_800_000_000_000;

/** A whole answer as serve/home.rs sends it. */
function answer(): Record<string, unknown> {
  return {
    generated_at_ms: NOW,
    freshness: { generated_at_ms: NOW, stale_after_ms: 180_000, frozen_after_ms: 600_000, incomplete: [] },
    system_status: {
      tone: "attention",
      reasons: [{ kind: "resident_missing", residents: ["Supply PA"] }],
      host_resources: {
        memory: { available_bytes: 8 * 1024 ** 3, total_bytes: 16 * 1024 ** 3, low: false },
        disk: { label: "workspace", available_bytes: 90 * 1024 ** 3, total_bytes: 200 * 1024 ** 3, low: false },
      },
    },
    cluster: {
      topology: {
        kind: "cluster",
        control_plane_online: true,
        workers_online: 2,
        workers_degraded: 0,
        workers_offline: 1,
        total_nodes: 4,
      },
      nodes: [
        { name: "control-plane", kind: "control_plane", state: "live", last_seen_ms: NOW },
        { name: "n199", kind: "worker", state: "live", last_seen_ms: NOW - 5_000 },
        { name: "n252", kind: "worker", state: "live", last_seen_ms: NOW - 4_000 },
        { name: "old", kind: "worker", state: "lost", last_seen_ms: null },
      ],
    },
    supervisor: {
      state: {
        kind: "active",
        session_id: "session_supervisor",
        agent_id: "agent_supervisor",
        host: "control-plane",
        last_seen_ms: NOW - 1_000,
        since_ms: NOW - 9_000,
        task_label: "supervisor · reviewing the report of task 162",
        summary: "Bash · cargo test",
      },
      latest_notes: [{ text: "deploy ffc9fe7", at_ms: NOW - 60_000, standing: "current", tasks: [{ id: 198, state: "accepted" }] }],
      all_notes: [{ text: "deploy ffc9fe7", at_ms: NOW - 60_000, standing: "current", tasks: [{ id: 198, state: "accepted" }] }],
      all_notes_count: 1,
    },
    always_on: {
      running: 1,
      expected: 2,
      restarts_24h: 0,
      missing: [{ id: "session_res_pa", role: "resident", name: "Supply PA", reason: "unreachable" }],
      residents: [{ name: "Supply PA", remote: false, state: { kind: "down", reason: "unreachable" } }],
    },
    agents: {
      running: 1,
      idle: 0,
      waiting_human: 0,
      unreachable: 0,
      total: 1,
      items: [
        {
          session_id: "session_w1",
          agent_id: "agent_w1",
          role: { kind: "worker" },
          bucket: "running",
          since_ms: NOW - 3_000,
          task: { mission_id: 4, mission_name: "Spawn RSI", task_id: 21, title: "Fix the gate", state_label: "in work" },
          doing: { kind: "tool", tool: "Bash", summary: "cargo test" },
          label: null,
        },
      ],
    },
    missions: {
      active: 1,
      halted: 0,
      paused: 0,
      idle: 0,
      completed: 2,
      total: 3,
      tasks: { total: 4, completed: 1, in_flight: 2, blocked: 0, landed_today: 1, completion_pct: 25 },
      items: [
        {
          id: 4,
          name: "Spawn RSI",
          status: { kind: "active" },
          total_tasks: 4,
          completed_tasks: 1,
          in_flight_tasks: 2,
          blocked_tasks: 0,
          completion_pct: 25,
          landed_today: 1,
          in_flight: [{ task_id: 21, title: "Fix the gate", state_label: "in work", since_ms: NOW, conflicts: 0, earlier_conflicts: 0 }],
          last_rejection: null,
        },
      ],
    },
    action_required: {
      act_count: 1,
      know_count: 0,
      items: [
        {
          key: "approval:p1",
          tone: "act",
          since_ms: NOW - 50,
          session_id: "session_w1",
          agent_id: "agent_w1",
          subject: { kind: "prompt", approval_kind: "permission", label: "Bash", summary: "rm -rf target", excerpt: "..." },
          capability: {
            kind: "choices",
            approval_id: "p1",
            session_id: "session_w1",
            options: [{ id: "1", label: "Yes", action: "allow", keys: ["1"], danger: false }],
          },
        },
      ],
    },
  };
}

test("the page reads the server's answer as its ADT says", () => {
  const home = normalizeHome(answer());
  assert.equal(home.cluster.topology.kind, "cluster");
  assert.equal(home.supervisor.state.kind, "active");
  assert.equal(home.action_required.items[0].capability.kind, "choices");
  assert.deepEqual(home.system_status.reasons, [{ kind: "resident_missing", residents: ["Supply PA"] }]);
  assert.equal(home.system_status.host_resources.disk?.label, "workspace");
});

test("the server's own answer (serve/home/tests.rs writes the same JSON) reads whole and is said", () => {
  const raw = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const home = normalizeHome(raw);
  assert.deepEqual(home, raw, "the strict reader keeps every field the server sends");
  assert.equal(clusterWords(home.cluster.topology, "zh").line, "控制面 + 1/2 工作节点在线 · 1 离线");
  assert.equal(supervisorBadge(home.supervisor.state, "zh").label.length > 0, true);
  assert.equal(home.action_required.act_count, home.action_required.items.filter((item) => item.tone === "act").length);
  const agents = home.agents;
  assert.equal(agents.running + agents.idle + agents.waiting_human + agents.unreachable, agents.total);
  for (const reason of home.system_status.reasons) {
    assert.ok(reasonWords(reason, "zh").text.length > 0, reason.kind);
  }
  for (const item of home.action_required.items) {
    const words = subjectWords(item, "zh", home.generated_at_ms);
    assert.ok(words.title.length > 0 && !/undefined|NaN|\[object Object\]/.test(JSON.stringify(words)), item.key);
  }
});

test("a tag outside its closed set, or a field of the wrong type, is refused at once", () => {
  const unknownReason = answer();
  (unknownReason.system_status as { reasons: unknown[] }).reasons = [{ kind: "mood", why: "?" }];
  assert.throws(() => normalizeHome(unknownReason), HomeSchemaError);
  const badTopology = answer();
  (badTopology.cluster as { topology: unknown }).topology = { kind: "cluster" };
  assert.throws(() => normalizeHome(badTopology), /cluster\.topology\.control_plane_online is not a boolean/);
  const badState = answer();
  (badState.supervisor as { state: unknown }).state = { kind: "sleeping" };
  assert.throws(() => normalizeHome(badState), /supervisor\.state\.kind/);
  const badCapability = answer();
  const item = (badCapability.action_required as { items: Array<Record<string, unknown>> }).items[0];
  item.capability = { kind: "teleport" };
  assert.throws(() => normalizeHome(badCapability), /capability\.kind/);
  assert.throws(() => normalizeHome(null), /home is not an object/);
});

test("each resident's state is read by its kind, and an unknown kind or field is refused", () => {
  const residents = [
    { name: "acme_core", remote: true, state: { kind: "working", task: 31 } },
    { name: "acme_docs", remote: true, state: { kind: "idle" } },
    { name: "acme_local", remote: false, state: { kind: "down", reason: "no_session" } },
    { name: "acme_web", remote: true, state: { kind: "waiting", children: [32, 33] } },
  ];
  const raw = answer();
  (raw.always_on as { residents: unknown[] }).residents = residents;
  const home = normalizeHome(raw);
  assert.deepEqual(home.always_on.residents, residents);
  assert.deepEqual(
    home.always_on.residents.map((resident) => resident.state.kind),
    ["working", "idle", "down", "waiting"],
  );
  const refuse = (state: unknown, message: RegExp) => {
    const bad = answer();
    (bad.always_on as { residents: unknown[] }).residents = [{ name: "acme_core", remote: true, state }];
    assert.throws(() => normalizeHome(bad), HomeSchemaError);
    assert.throws(() => normalizeHome(bad), message);
  };
  refuse({ kind: "napping" }, /always_on\.residents\[0\]\.state\.kind/);
  refuse({ kind: "working" }, /always_on\.residents\[0\]\.state\.task is not a number/);
  refuse({ kind: "waiting", children: ["32"] }, /state\.children\[0\] is not a number/);
  refuse({ kind: "down", reason: "asleep" }, /always_on\.residents\[0\]\.state\.reason/);
  const noResidents = answer();
  delete (noResidents.always_on as { residents?: unknown }).residents;
  assert.throws(() => normalizeHome(noResidents), /always_on\.residents is not an array/);
  const badRemote = answer();
  (badRemote.always_on as { residents: unknown[] }).residents = [{ name: "x", remote: "yes", state: { kind: "idle" } }];
  assert.throws(() => normalizeHome(badRemote), /always_on\.residents\[0\]\.remote is not a boolean/);
});

test("the Nodes tile says the server's topology: single host only when it says so", () => {
  assert.deepEqual(clusterWords({ kind: "single_host" }, "zh"), { figure: "1", line: "单机控制面", warn: false });
  const cluster = clusterWords(
    { kind: "cluster", control_plane_online: true, workers_online: 2, workers_degraded: 0, workers_offline: 1, total_nodes: 4 },
    "zh",
  );
  assert.equal(cluster.figure, "2/3");
  assert.equal(cluster.line, "控制面 + 2/3 工作节点在线 · 1 离线");
  assert.equal(cluster.warn, true);
  const allUp = clusterWords(
    { kind: "cluster", control_plane_online: true, workers_online: 2, workers_degraded: 0, workers_offline: 0, total_nodes: 3 },
    "en",
  );
  assert.equal(allUp.line, "Control plane + 2 workers online");
  assert.ok(!allUp.line.includes("Single host"));
  assert.equal(clusterWords({ kind: "unknown" }, "en").figure, "—");
});

test("every reason is said in words, with its own tone", () => {
  const reasons: HealthReason[] = [
    { kind: "outage_alert", alerts: [{ key: "j", kind: "judge_down", subject: "judge" }] },
    { kind: "node_offline", nodes: ["n252"] },
    { kind: "mission_halted", missions: [{ id: 4, name: "Spawn RSI" }] },
    { kind: "supervisor_down", cause: "unreachable" },
    { kind: "disk_full", label: "tmpdir", free_bytes: 1024 ** 3, floor_bytes: 2 * 1024 ** 3 },
    { kind: "resident_missing", residents: ["Supply PA"] },
    { kind: "node_degraded", nodes: ["n199"] },
    { kind: "agents_unreachable", count: 2 },
    { kind: "human_action_needed", count: 3 },
    { kind: "low_memory", available_bytes: 1024 ** 3, warn_bytes: 2 * 1024 ** 3 },
    { kind: "low_disk", label: "workspace", free_bytes: 5 * 1024 ** 3, warn_bytes: 10 * 1024 ** 3 },
    { kind: "freshness_stale", sources: ["approvals", "nodes"] },
  ];
  const zh = reasons.map((reason) => reasonWords(reason, "zh").text);
  assert.deepEqual(zh, [
    "基础设施告警：模型评审无响应 · judge",
    "节点离线：n252",
    "任务阻断：#4 Spawn RSI",
    "主控失联",
    "磁盘 tmpdir 将满 · 剩 1.0 GiB，已停止新执行",
    "常驻未运行：Supply PA",
    "节点降级：n199",
    "2 个执行者失联",
    "3 项待你处理",
    "内存不足 · 剩 1.0 GiB",
    "磁盘 workspace 不足 · 剩 5.0 GiB",
    "部分数据未读到：待回答提示、节点",
  ]);
  assert.deepEqual(
    reasons.map(reasonTone),
    ["degraded", "degraded", "degraded", "degraded", "degraded", ...Array(7).fill("attention")],
  );
  assert.equal(reasonWords({ kind: "node_offline", nodes: ["a", "b", "c", "d"] }, "en").text, "Node offline: a, b, c +1");
});

test("the supervisor's five states each have a badge and a line", () => {
  const seen = { session_id: "s", agent_id: "a", host: "control-plane", last_seen_ms: NOW };
  const states: SupervisorState[] = [
    { ...seen, kind: "active", since_ms: NOW, task_label: "t", summary: "Bash · cargo test" },
    { ...seen, kind: "idle", since_ms: NOW, summary: null },
    { ...seen, kind: "needs_human", since_ms: NOW, reason_code: "question", question: "Deploy?", summary: null },
    { ...seen, kind: "unreachable", reason: "not_watched" },
    { kind: "not_started", reason: { kind: "ended", how: "exited", at_ms: NOW - 3 * 3_600_000 } },
  ];
  assert.deepEqual(
    states.map((state) => supervisorBadge(state, "zh").label),
    ["运行中", "空闲", "等待人工", "失联", "未启动"],
  );
  assert.equal(supervisorLine(states[0], "en", NOW), "Bash · cargo test");
  assert.equal(supervisorLine(states[2], "zh", NOW), "向你提问：Deploy?");
  assert.equal(supervisorLine(states[4], "en", NOW), "Its session ended (exited), 3 h ago");
  assert.equal(supervisorBadge({ kind: "not_started", reason: { kind: "not_configured" } }, "en").tone, "neutral");
  assert.equal(supervisorBadge({ kind: "not_started", reason: { kind: "no_session" } }, "en").tone, "danger");
});

test("an agent is named by its role and task; what it does is its doing, else its bucket", () => {
  const home = normalizeHome(answer());
  const worker = home.agents.items[0];
  assert.equal(homeAgentName(worker, "en"), "worker · Spawn RSI T21");
  assert.equal(homeAgentName({ ...worker, role: { kind: "resident", name: "pa" }, task: null }, "zh"), "常驻 · pa");
  assert.equal(homeAgentName({ ...worker, role: { kind: "supervisor" } }, "zh"), "主控");
  assert.equal(doingText(worker, "en"), "running Bash · cargo test");
  assert.equal(doingText({ ...worker, doing: { kind: "status" }, bucket: "idle" }, "zh"), "空闲");
  assert.equal(doingText({ ...worker, doing: { kind: "task_step", state_label: "gating" } }, "zh"), "门禁中");
});

test("an action item's words come from its subject", () => {
  const halted = subjectWords(
    {
      tone: "act",
      agent_id: null,
      session_id: null,
      subject: { kind: "mission_halted", mission_id: 4, mission_name: "Spawn RSI", reason: "a validator failed", gone: [] },
    },
    "en",
    NOW,
  );
  assert.equal(halted.title, "Mission #4 Spawn RSI is halted");
  assert.equal(halted.detail, "a validator failed");
  const told = subjectWords(
    {
      tone: "know",
      agent_id: null,
      session_id: null,
      subject: { kind: "escalation", why: "stalled", line: "task #221 (mission #6) has not moved from step judgement for 1h31m (bound 1h00m): next", label: null },
    },
    "en",
    NOW,
  );
  assert.equal(told.detail, "T221 waiting for its judgement 1h31m (bound 1h) · the supervisor was told");
  // With an agent, the line says who is stuck and where, in one line.
  const named = subjectWords(
    {
      tone: "act",
      agent_id: "agent_worker_objective_2",
      session_id: "session_worker_objective_2",
      subject: { kind: "escalation", why: "blocked", line: "waiting on a permission", label: "Supply PA · Implement extras" },
    },
    "en",
    NOW,
  );
  assert.equal(named.detail, "Supply PA · Implement extras · waiting on a permission");
  const hold = subjectWords(
    {
      tone: "act",
      agent_id: null,
      session_id: null,
      subject: { kind: "source_held", source: "spawn", waiting: 2, reason: "deploy", expires_ms: NOW + 10 * 60_000 },
    },
    "en",
    NOW,
  );
  assert.equal(hold.title, "Source held, expires in 10 min");
  assert.equal(hold.detail, "spawn · 2 tasks waiting · deploy");
});

test("a copy's freshness is its age against the server's own thresholds", () => {
  const freshness = { generated_at_ms: NOW, stale_after_ms: 180_000, frozen_after_ms: 600_000 };
  assert.equal(copyFreshness(freshness, NOW, NOW + 60_000).level, "fresh");
  assert.equal(copyFreshness(freshness, NOW, NOW + 180_000).level, "aging");
  assert.equal(copyFreshness(freshness, NOW, NOW + 600_000).level, "frozen");
  assert.equal(copyFreshness(freshness, null, NOW + 700_000).level, "frozen", "never read: its own age");
});

test("Home computes nothing: no page module joins the raw reads Home's model replaced", () => {
  const read = (path: string) => readFileSync(new URL(`../src/${path}`, import.meta.url), "utf8");
  for (const file of ["components/home/Home.tsx", "components/home/HomeView.tsx", "components/fleet/FleetView.tsx"]) {
    const src = read(file);
    for (const gone of ["needsYou", "missionProgressSummary", "buildSystemStatusModel", "agentsNow", "missingAlwaysOn", "groupAgents", "latestNotes", "mergeActions"]) {
      assert.ok(!src.includes(gone), `${file} does not compute ${gone}`);
    }
  }
  const home = read("components/home/Home.tsx");
  assert.ok(home.includes("export function SupervisorCard"), "the supervisor's card is always drawn");
  assert.ok(!/if \(supervisor[^)]*\) return null/.test(home), "never hidden");
  assert.match(home, /data-testid="system-reasons"/, "the reasons sit beside the tone");
});

test("an approval's label is said in words: a judge's reason code never shows raw", () => {
  const waiting = (label: string, ask: "question" | null = null, text: string | null = null) =>
    subjectWords(
      { tone: "act", agent_id: "agent_supervisor", session_id: "session_supervisor", subject: { kind: "agent_waiting", ask, text, label } },
      "zh",
      NOW,
    );
  assert.equal(waiting("WAITING_FOR_USER_INPUT").detail, "等待你回复");
  assert.equal(waiting("WAITING_FOR_SOMETHING_NEW").detail, "它在等你处理");
  assert.equal(waiting("Asks whether to open the PR").detail, "Asks whether to open the PR");
  assert.equal(waiting("", "question").detail, "它在等你回复");
  assert.equal(waiting("WAITING_FOR_USER_INPUT", "question", "Open the PR now?").detail, "Open the PR now?");
  const prompt = subjectWords(
    {
      tone: "act",
      agent_id: null,
      session_id: null,
      subject: { kind: "prompt", approval_kind: "attention", label: "WAITING_FOR_USER_INPUT", summary: null, excerpt: "" },
    },
    "zh",
    NOW,
  );
  assert.ok(!JSON.stringify(prompt).includes("WAITING_FOR"), JSON.stringify(prompt));
});

test("a ledger task stall says who stopped it and links to the task (#729)", () => {
  const item = {
    key: "task_stall:61",
    tone: "act" as const,
    agent_id: null,
    session_id: null,
    subject: {
      kind: "task_stall" as const,
      task: 61,
      task_state: "revise",
      job: "job_61",
      job_state: "dead_letter",
      reason: "its remote job is dead-lettered and no successor job is planned",
      node: "node-a",
    },
  };
  const words = subjectWords(item, "en", NOW);
  assert.equal(words.title, "T61's remote job is dead-lettered; no one will pick it up");
  assert.equal(
    words.detail,
    "its remote job is dead-lettered and no successor job is planned · last on node-a",
  );
  assert.deepEqual(actionDestination(item), {
    kind: "hash",
    href: "#/missions?task=61",
    zh: "查看任务 T61",
    en: "Open T61",
  });
  assert.equal(subjectWords({ ...item, subject: { ...item.subject, job_state: "queued" } }, "zh", NOW).title, "任务 T61 无人推进");
});

// ---------------------------------------------------------------------------
// Deep-link destinations: every system pill and action row answers somewhere
// ---------------------------------------------------------------------------

test("every system reason pill carries a real destination (no dead href: null)", () => {
  const cases: Array<[HealthReason, string]> = [
    [{ kind: "outage_alert", alerts: [{ key: "j", kind: "judge_down", subject: "judge" }] }, "#action-required"],
    [{ kind: "human_action_needed", count: 3 }, "#action-required"],
    [{ kind: "supervisor_down", cause: "unreachable" }, "#/fleet/session_supervisor"],
    [{ kind: "node_offline", nodes: ["n252"] }, "#/hardware?node=n252"],
    [{ kind: "node_offline", nodes: [] }, "#/hardware"],
    [{ kind: "node_degraded", nodes: ["n199"] }, "#/hardware?node=n199"],
    [{ kind: "node_degraded", nodes: [] }, "#/hardware"],
    [{ kind: "mission_halted", missions: [{ id: 4, name: "RSI" }] }, "#/missions?mission=4"],
    [{ kind: "mission_halted", missions: [] }, "#/missions"],
    [{ kind: "freshness_stale", sources: ["nodes"] }, "#/hardware"],
    [{ kind: "disk_full", label: "tmpdir", free_bytes: 1, floor_bytes: 2 }, "#/hardware"],
    [{ kind: "low_memory", available_bytes: 1, warn_bytes: 2 }, "#/hardware"],
    [{ kind: "low_disk", label: "workspace", free_bytes: 1, warn_bytes: 2 }, "#/hardware"],
    [{ kind: "resident_missing", residents: ["Docs"] }, "#/agents"],
    [{ kind: "agents_unreachable", count: 2 }, "#/agents"],
  ];
  for (const [reason, expectedHref] of cases) {
    const words = reasonWords(reason, "en");
    assert.equal(words.href, expectedHref, `${reason.kind} -> ${expectedHref}`);
    assert.ok(words.text.length > 0);
  }
  // Node names are URI-encoded.
  assert.equal(
    reasonWords({ kind: "node_offline", nodes: ["node a/b"] }, "en").href,
    "#/hardware?node=node%20a%2Fb",
  );
});

function actionItem(overrides: Partial<HomeActionItem> & Pick<HomeActionItem, "subject">): HomeActionItem {
  return {
    key: "k",
    tone: "act",
    since_ms: NOW,
    session_id: null,
    agent_id: null,
    capability: { kind: "info_only" },
    ...overrides,
  };
}

test("actionDestination routes halted missions and held sources", () => {
  const halted = actionItem({
    key: "halted:4",
    subject: { kind: "mission_halted", mission_id: 4, mission_name: "RSI", reason: "x", gone: [] },
  });
  assert.deepEqual(actionDestination(halted), {
    kind: "hash",
    href: "#/missions?mission=4",
    zh: "查看任务线",
    en: "Open mission",
  });
  const held = actionItem({
    key: "hold:5",
    subject: { kind: "source_held", source: "spawn", waiting: 2, reason: null, expires_ms: null },
  });
  assert.equal(actionDestination(held)?.kind, "hash");
  assert.equal((actionDestination(held) as { href: string }).href, "#/missions");
});

test("actionDestination routes task/mission alerts from subject and alert_key", () => {
  const taskAlert = actionItem({
    key: "alert:task_gate_wait_stalled:22:1799",
    session_id: "session_w2",
    agent_id: "agent_w2",
    capability: { kind: "read_only", command: "spawn task restart --id 22" },
    subject: {
      kind: "alert",
      alert_key: "task_gate_wait_stalled:22:1799",
      alert_kind: "task_gate_wait_stalled",
      subject: "task #22",
      text: "stalled",
    },
  });
  assert.deepEqual(actionDestination(taskAlert), {
    kind: "hash",
    href: "#/missions?task=22",
    zh: "查看任务 T22",
    en: "Open T22",
  });

  const missionAlert = actionItem({
    subject: {
      kind: "alert",
      alert_key: "mission_halted:4",
      alert_kind: "mission_halted",
      subject: "mission #4",
      text: "halted",
    },
  });
  assert.equal((actionDestination(missionAlert) as { href: string }).href, "#/missions?mission=4");

  // The id may live only in the alert key's prose form.
  const keyOnly = actionItem({
    subject: { kind: "alert", alert_key: "x", alert_kind: "task_stalled", subject: "task #7 has no output", text: "" },
  });
  assert.equal((actionDestination(keyOnly) as { href: string }).href, "#/missions?task=7");
});

test("actionDestination routes session-named alerts to the agent and infra kinds to hardware/scorecard", () => {
  const stuck = actionItem({
    subject: {
      kind: "alert",
      alert_key: "agent_stuck:session_gone",
      alert_kind: "agent_stuck",
      subject: "session_gone",
      text: "stuck",
    },
  });
  assert.deepEqual(actionDestination(stuck), {
    kind: "agent",
    sessionId: "session_gone",
    zh: "打开 Agent",
    en: "Open agent",
  });

  for (const kind of ["node_lost", "disk_low", "load_high", "memory_low", "tmpfs_high"]) {
    const item = actionItem({
      subject: { kind: "alert", alert_key: `${kind}:1`, alert_kind: kind, subject: kind, text: "" },
    });
    assert.equal((actionDestination(item) as { href: string }).href, "#/hardware", kind);
  }
  for (const kind of ["drill_failed", "backup_budget"]) {
    const item = actionItem({
      subject: { kind: "alert", alert_key: `${kind}:1`, alert_kind: kind, subject: kind, text: "" },
    });
    assert.equal((actionDestination(item) as { href: string }).href, "#/scorecard", kind);
  }

  // An unknown alert with a resolved session falls back to the agent.
  const fallback = actionItem({
    session_id: "session_w1",
    subject: { kind: "alert", alert_key: "future:1", alert_kind: "some_future_kind", subject: "host", text: "" },
  });
  assert.deepEqual(actionDestination(fallback), {
    kind: "agent",
    sessionId: "session_w1",
    zh: "打开 Agent",
    en: "Open agent",
  });
  // Nothing to route.
  const nowhere = actionItem({
    subject: { kind: "alert", alert_key: "future:2", alert_kind: "some_future_kind", subject: "x", text: "" },
  });
  assert.equal(actionDestination(nowhere), null);
});

test("actionDestination parses task/mission ids from escalation lines and falls back to the session", () => {
  const taskEsc = actionItem({
    key: "attention:stall-22:session_w2",
    session_id: "session_w2",
    agent_id: "agent_w2",
    tone: "know",
    capability: { kind: "info_only" },
    subject: {
      kind: "escalation",
      why: "stalled",
      line: "task #22 (mission #4) has not moved from step judgement for 1h31m",
      label: "agent_w2",
    },
  });
  assert.equal((actionDestination(taskEsc) as { href: string }).href, "#/missions?task=22");

  const missionEsc = actionItem({
    subject: {
      kind: "escalation",
      why: "stalled",
      line: "mission #4 has been halted for 2h; only a human resumes it",
      label: null,
    },
  });
  assert.equal((actionDestination(missionEsc) as { href: string }).href, "#/missions?mission=4");

  const diskEsc = actionItem({
    session_id: "host",
    subject: { kind: "escalation", why: "attention", line: "disk is low", label: null },
  });
  assert.deepEqual(actionDestination(diskEsc), {
    kind: "agent",
    sessionId: "host",
    zh: "打开 Agent",
    en: "Open agent",
  });
});

test("a node's availability class (issue #622): only always_on false is intermittent; an older answer is always on", () => {
  assert.deepEqual(nodeAvailability({ always_on: true }), { kind: "always_on" });
  assert.deepEqual(nodeAvailability({ always_on: false }), { kind: "intermittent" });
  const fixture = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  fixture.cluster.nodes[1].always_on = false;
  delete fixture.cluster.nodes[2].always_on;
  const home = normalizeHome(fixture);
  assert.deepEqual(nodeAvailability(home.cluster.nodes[1]), { kind: "intermittent" });
  assert.deepEqual(nodeAvailability(home.cluster.nodes[2]), { kind: "always_on" }, "absent: always on");
  fixture.cluster.nodes[1].always_on = "false";
  assert.throws(() => normalizeHome(fixture), /cluster\.nodes\[1\]\.always_on/);
});

// #748: Home reads a queued remote work thread and its remote block, and
// the strict bucket invariant includes queued.
test("home reads a queued remote agent with its node/task block", () => {
  const raw = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8")) as Record<string, any>;
  raw.agents.queued = 1;
  raw.agents.total = raw.agents.total + 1;
  raw.agents.items.push({
    session_id: "agent_worker_green_95",
    agent_id: "agent_worker_main_green_reflink_95",
    role: { kind: "worker" },
    bucket: "queued",
    since_ms: NOW - 30_000,
    task: {
      mission_id: 1,
      mission_name: "Green reflink: batch",
      task_id: 95,
      title: "Green reflink worker",
      state_label: "queued for a node",
    },
    doing: { kind: "status" },
    label: null,
    remote: {
      job_id: "agent-748-worker-02",
      state: "queued",
      node: null,
      engine: "claude",
      model: "claude-opus-5-5",
      mission_id: 1,
      task_id: 95,
      resident_name: null,
      since_ms: NOW - 30_000,
    },
  });
  const home = normalizeHome(raw);
  assert.equal(home.agents.queued, 1);
  assert.equal(
    home.agents.running + home.agents.queued + home.agents.idle + home.agents.waiting_human + home.agents.unreachable,
    home.agents.total,
  );
  const queued = home.agents.items.find((item) => item.bucket === "queued");
  assert.ok(queued);
  assert.equal(queued?.agent_id, "agent_worker_main_green_reflink_95");
  assert.equal(queued?.task?.title, "Green reflink worker");
  assert.equal(queued?.remote?.job_id, "agent-748-worker-02");
  assert.equal(queued?.remote?.state, "queued");
  assert.equal(bucketWords("queued", "zh"), "排队中");
  assert.equal(bucketWords("queued", "en"), "queued");

  // A remote resident the board page omitted still reads by its real name
  // when it has no task line; with a task the name line leads with the task.
  const residentTask = { ...queued!, role: { kind: "resident", name: "langlogic" } as const };
  assert.match(homeAgentName(residentTask, "zh"), /常驻/);
  const residentIdle = { ...queued!, task: null, role: { kind: "resident", name: "langlogic" } as const };
  assert.match(homeAgentName(residentIdle, "zh"), /langlogic/);
});

test("home reads task_recovery action items, handler ownership, and deep links (#735)", () => {
  const raw = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8")) as Record<string, any>;
  raw.missions.items[0].in_flight.push({
    task_id: 735,
    title: "Auto recovery task",
    state_label: "in work",
    since_ms: NOW - 10_000,
    conflicts: 0,
    earlier_conflicts: 0,
    handler: {
      kind: "auto_retry",
      next_retry_at_ms: NOW + 60_000,
      attempt: 1,
      max_attempts: 3,
    },
    next_retry_at_ms: NOW + 60_000,
  });
  raw.action_required.items.push({
    key: "task_recovery:735:reconcile_billing",
    tone: "know",
    since_ms: NOW - 5_000,
    session_id: null,
    agent_id: "agent_w_735",
    subject: {
      kind: "task_recovery",
      task_id: 735,
      mission_name: "Alpha",
      handler: { kind: "human", reason: { kind: "reconcile_billing" } },
      phase_kind: "reconcile_billing",
      reason: "upstream billed 2 distinct charges",
      next_retry_at_ms: null,
      bill_count: 2,
      total_usd: "0.60",
    },
    capability: { kind: "info_only" },
    attention: { kind: "active" },
  });
  raw.action_required.know_count += 1;

  const home = normalizeHome(raw);
  const flight = home.missions.items[0].in_flight.find((t) => t.task_id === 735);
  assert.equal(flight?.handler?.kind, "auto_retry");
  assert.equal(flight?.next_retry_at_ms, NOW + 60_000);

  const item = home.action_required.items.find((i) => i.key === "task_recovery:735:reconcile_billing");
  assert.ok(item);
  assert.equal(item.tone, "know");
  const words = subjectWords(item, "zh", NOW);
  assert.ok(words.title.includes("T735"));
  assert.ok(words.detail?.includes("2 笔账单"));
  assert.deepEqual(actionDestination(item), {
    kind: "hash",
    href: "#/missions?task=735",
    zh: "查看任务 T735",
    en: "Open T735",
  });
});
