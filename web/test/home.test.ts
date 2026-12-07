// Home's words (web/src/home.ts): the helpers that word what they are
// given. Home's figures themselves (needs, missions today, agents by
// status, the supervisor's notes, system status) are the server's now
// (`GET /api/home`, crates/spawn-cli/src/serve/home/tests.rs); the reader
// and words of that model are web/test/homeModel.test.ts.

import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import type { Alert } from "../src/api.ts";
import type { FleetAgent } from "../src/fleet.ts";
import {
  currentToolText,
  agentMatches,
  agentName,
  agentNameText,
  agentNames,
  agentSearchFields,
  alertTitle,
  conflictText,
  shortAgentId,
  taskLabelText,
  oneLine,
} from "../src/home.ts";
import type { Mission, Missions, MissionTask } from "../src/missions.ts";
import { fleetContext } from "../src/ordering.ts";

const NOW = 1_794_224_000_000;
const MIN = 60_000;
const HOUR = 60 * MIN;

function agent(session: string, fields: Partial<FleetAgent> = {}): FleetAgent {
  return {
    session_id: session,
    agent_id: session.replace("session_", "agent_"),
    role: "worker",
    role_rank: 2,
    engine: "claude",
    live: true,
    execution_id: "exec_1",
    started_at_ms: NOW - 2 * HOUR,
    ended_at_ms: null,
    state: "WAITING",
    state_since_ms: NOW - 10 * MIN,
    attention: false,
    judged_at_ms: null,
    task: null,
    activity: {
      current_tool: null,
      current_tool_summary: null,
      jobs: [],
      last_event_name: "screen.observed",
      turn_open: null,
      turn_at_ms: null,
      last_event_at_ms: NOW - MIN,
      event_count: 10,
      tool_calls: 3,
      executions: 1,
    },
    judgement: null,
    status: { kind: "idle", since_ms: NOW - 10 * MIN },
    delivered_task: null,
    watched: true,
    label: null,
    task_title: null,
    mission_name: null,
    ...fields,
  } as FleetAgent;
}

function task(id: number, state: MissionTask["state"], fields: Partial<MissionTask> = {}): MissionTask {
  return {
    id,
    kind: "objective",
    agent_id: null,
    session_id: null,
    brief: null,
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
    stages: [],
    model: null,
    created_at_ms: NOW - 3 * HOUR,
    updated_at_ms: NOW - HOUR,
    label: null,
    task_title: `Task ${id}`,
    mission_name: null,
    ...fields,
  } as MissionTask;
}

function mission(id: number, name: string, tasks: MissionTask[], fields: Partial<Mission> = {}): Mission {
  return {
    id,
    text: name,
    mission_name: name,
    origin: null,
    sources: [],
    state: "active",
    summary: null,
    gate: "scripts/rsi/gate.sh",
    accept: "gate",
    budget: null,
    baseline: null,
    halted: null,
    objectives: null,
    hold: null,
    created_at_ms: NOW - 48 * HOUR,
    updated_at_ms: NOW - HOUR,
    tasks,
    ...fields,
  } as Mission;
}

function missions(list: Mission[], holds: Missions["holds"] = []): Missions {
  return { missions: list, residents: [], holds };
}

function alert(key: string, kind: string, subject: string, fields: Partial<Alert> = {}): Alert {
  return {
    key,
    kind,
    subject,
    state: "open",
    fired_event_id: 1,
    fired_at_ms: NOW - HOUR,
    evidence: {},
    cleared_event_id: null,
    cleared_at_ms: null,
    cleared_evidence: null,
    text: `${subject}: ${kind}`,
    ...fields,
  };
}

test("a dispatcher stall reads as one line; another line keeps its first clause; the whole text is kept for expanding", () => {
  assert.equal(
    oneLine(
      "task #221 (mission #6) has not moved from step judgement for 1h31m (bound 1h00m): the gate of mission #6 judges it next; ready since task.reported",
    ),
    "T221 waiting for its judgement 1h31m (bound 1h)",
  );
  assert.equal(oneLine("disk space on this host: 1.2 GiB free"), "disk space on this host");
  assert.equal(oneLine("no colon here"), "no colon here");
});

test("a resident on a task is named by its mission, as a worker is; without one, by its own name", () => {
  const supply = mission(6, "Supply PA", [
    task(221, "reported", { session_id: "session_resident_supply", agent_id: "agent_resident_supply" }),
  ]);
  const raw = missions([supply]);
  raw.residents = [{ name: "supply", agent_id: "agent_resident_supply", session_id: "session_resident_supply" } as Missions["residents"][number]];
  const context = fleetContext(raw);
  assert.equal(agentName(agent("session_resident_supply", { role: "rsi" }), context), "resident · Supply PA T221");
  const idle = fleetContext({ ...raw, missions: [] });
  assert.equal(agentName(agent("session_resident_supply", { role: "rsi" }), idle), "resident · supply");
});

test("a raw id shortens to its words, and a hex run of eight or more is dropped", () => {
  assert.equal(shortAgentId("agent_term_n252_agent-e645f_2e5c874c4dfd8834"), "term n252 agent e645f");
  assert.equal(shortAgentId("agent_worker_objective_2"), "worker objective 2");
  // Nothing but a hex run: dropping it would leave the row nameless.
  assert.equal(shortAgentId("agent_deadbeefcafebabe"), "deadbeefcafebabe");
  assert.equal(shortAgentId("session_supervisor"), "supervisor");
});

test("an open tool reads as its key input; a call recorded without one reads as the tool alone", () => {
  const base = agent("x").activity;
  assert.equal(currentToolText({ ...base, current_tool: "Read", current_tool_summary: "web/src/home.ts:1-80" }), "Read · web/src/home.ts:1-80");
  assert.equal(currentToolText({ ...base, current_tool: "Read", current_tool_summary: null }), "Read");
  assert.equal(currentToolText({ ...base, current_tool: null, current_tool_summary: "stale" }), null);
});

test("every agent has one name, its worker's from its open task, else its latest", () => {
  const supply = mission(6, "Supply PA", [
    task(222, "working", { session_id: "session_worker_objective_239", agent_id: "agent_worker_objective_239", task_title: "holds on a cart" } as Partial<MissionTask>),
    task(220, "landed", { session_id: "session_worker_objective_101", agent_id: "agent_worker_objective_101" }),
  ]);
  const context = fleetContext(missions([supply]));
  const names = agentNames(
    [
      agent("session_supervisor", { role: "supervisor" }),
      agent("session_worker_objective_239"),
      agent("session_worker_objective_101", { live: false }),
      agent("session_smoke_transcript", { live: false }),
    ],
    context,
  );
  assert.equal(names.get("session_supervisor"), "supervisor");
  assert.equal(names.get("session_worker_objective_239"), "worker · Supply PA T222");
  assert.equal(names.get("session_worker_objective_101"), "worker · Supply PA T220", "an ended worker, by its latest task");
  assert.equal(names.get("session_smoke_transcript"), "agent_smoke_transcript", "no task: its id");
});

test("two workers on one task (a reassign) keep apart: the T-number and a short suffix from the session id", () => {
  const supply = mission(6, "Supply PA", [
    task(222, "working", { session_id: "session_worker_objective_244", agent_id: "agent_worker_objective_244" }),
    task(222, "cancelled", { session_id: "session_worker_objective_239", agent_id: "agent_worker_objective_239" }),
  ]);
  const context = fleetContext(missions([supply]));
  const pair = [agent("session_worker_objective_244"), agent("session_worker_objective_239", { live: false })];
  const names = agentNames(pair, context);
  assert.equal(names.get("session_worker_objective_244"), "worker · Supply PA T222 · 244");
  assert.equal(names.get("session_worker_objective_239"), "worker · Supply PA T222 · 239");
  // Last words alike: the last six characters.
  const alike = agentNames([agent("session_a_x", { agent_id: "agent_same" }), agent("session_b_x", { agent_id: "agent_same" })], fleetContext(missions([])));
  assert.equal(alike.get("session_a_x"), "agent_same · on_a_x");
  assert.equal(alike.get("session_b_x"), "agent_same · on_b_x");
  // Unique across the board, whatever collides.
  const many = agentNames([...pair, agent("session_worker_objective_239b", { live: false, agent_id: "agent_worker_objective_239" })], context);
  assert.equal(new Set(many.values()).size, 3, [...many.values()].join(" / "));
});

test("the search matches every word, case aside, in the name, the ids, the T-number, the title or the mission", () => {
  const supply = mission(6, "Supply PA", [
    task(220, "landed", { session_id: "session_worker_objective_101", agent_id: "agent_worker_objective_101", task_title: "Holds on a cart" } as Partial<MissionTask>),
  ]);
  const context = fleetContext(missions([supply]));
  const ended = agent("session_worker_objective_101", { live: false });
  const fields = agentSearchFields(ended, context, "worker · Supply PA T220");
  for (const query of ["t220", "T220", "supply cart", "objective_101", "agent_worker", "  worker   holds ", ""]) {
    assert.equal(agentMatches(query, fields), true, query);
  }
  for (const query of ["T221", "supply truck", "rsi"]) assert.equal(agentMatches(query, fields), false, query);
});

test("a source away from this host has its own title in Needs you (P12)", () => {
  assert.equal(
    alertTitle({ kind: "source_away", subject: "mission #4" }),
    "A mission's source is not a directory on this host · mission #4",
  );
});

test("a controller without the owner's landing has its own title in Needs you (P22)", () => {
  assert.equal(
    alertTitle({ kind: "controller_behind", subject: "mission #4" }),
    "A landing waits for its deploy · mission #4",
  );
});

test("a deploy that failed has its own title in Needs you (#54)", () => {
  assert.equal(
    alertTitle({ kind: "deploy_failed", subject: "deploy" }),
    "A deploy failed · deploy",
  );
});

test("a validator that fails on main too has its own title in Needs you", () => {
  assert.equal(
    alertTitle({ kind: "validator_defect", subject: "mission #4" }),
    "A validator fails on main too · mission #4",
  );
});

test("conflictText counts the task's own conflicts and its earlier attempts' together, from two (objective 073)", () => {
  assert.equal(conflictText(0), null);
  assert.equal(conflictText(1), null);
  assert.equal(conflictText(2), "sent back 2 times as a conflict");
  assert.equal(conflictText(1, 0), null);
  assert.equal(conflictText(0, 1), null);
  assert.equal(conflictText(1, 1), "sent back 2 times as a conflict, 1 on earlier attempts");
  assert.equal(conflictText(0, 2), "sent back 2 times as a conflict, 2 on earlier attempts");
  assert.equal(conflictText(3, 0), "sent back 3 times as a conflict");
});

test("Home's in-flight line shows the conflict text beside the task's state, in the warning tone", () => {
  const home = readFileSync(new URL("../src/components/home/Home.tsx", import.meta.url), "utf8");
  const start = home.indexOf("shown.map((task)");
  const end = home.indexOf("{hiddenCount > 0", start);
  assert.ok(start >= 0 && end > start, "MissionCompletionCard renders its in-flight tasks");
  const line = home.slice(start, end);
  // Worded in the page's locale from the counts, then shown beside the state.
  assert.match(line, /const conflict = conflictText\(task\.conflicts, task\.earlier_conflicts, locale\)/);
  assert.match(line, /\{conflict && \(\s*<span className="[^"]*text-warning[^"]*"[^>]*>\s*\{conflict\}/);
  assert.ok(line.indexOf("{conflict &&") < line.indexOf("taskLabelText(task.state_label, locale)"), "the text sits beside the state");
});

test("a message not taken says whether Spawn read the transcript since it was typed, from the alert's own evidence (S17)", () => {
  const unread = alert("message_not_taken:41", "message_not_taken", "session_resident", {
    evidence: { command: 41, typed: true, read_since_typed: 0 },
  });
  const heard = alert("message_not_taken:42", "message_not_taken", "session_worker", {
    evidence: { command: 42, typed: true, read_since_typed: 3 },
  });
  const older = alert("message_not_taken:43", "message_not_taken", "session_old", {
    evidence: { command: 43, typed: true },
  });
  assert.equal(alertTitle(unread), "Spawn has read nothing of a transcript since a message was typed · session_resident");
  assert.equal(alertTitle(heard), "A message was not taken · session_worker");
  assert.equal(alertTitle(older), "A message was not taken · session_old", "no evidence: said as before, never guessed");
  assert.equal(alertTitle({ kind: "message_not_taken", subject: "s" }), "A message was not taken · s");
});

test("a guardrail out of its range has its own title in Needs you (objective 089)", () => {
  assert.equal(
    alertTitle({ kind: "guardrail_out_of_range", subject: "guardrail storage.free_bytes" }),
    "A guardrail is out of its range · guardrail storage.free_bytes",
  );
});

test("Home words a task's state, an agent's role and the conflict line in Chinese, English kept as it was", () => {
  assert.equal(taskLabelText("in work", "zh"), "执行中");
  assert.equal(taskLabelText("waiting for its worker", "zh"), "等待执行者");
  assert.equal(taskLabelText("in work"), "in work");
  assert.equal(taskLabelText("some new state", "zh"), "some new state", "an unknown word stays as it is");
  assert.equal(agentNameText("supervisor", "zh"), "主控");
  assert.equal(agentNameText("worker · Supply PA T222", "zh"), "执行者 · Supply PA T222");
  assert.equal(agentNameText("resident · supply", "zh"), "常驻 · supply");
  assert.equal(agentNameText("worker · Supply PA T222", "en"), "worker · Supply PA T222");
  assert.equal(conflictText(2, 1, "zh"), "因冲突打回 3 次（1 次在早前尝试）");
  assert.equal(conflictText(1, 0, "zh"), null);
});

test("SystemStatusHero omits duplicate LinkHealthBadge (FleetView page header renders it)", () => {
  const home = readFileSync(new URL("../src/components/home/Home.tsx", import.meta.url), "utf8");
  assert.equal(home.includes("LinkHealthBadge"), false);
});
