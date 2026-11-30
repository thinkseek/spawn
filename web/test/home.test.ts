import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

import type { Attention } from "../src/attention.ts";
import type { FleetAgent } from "../src/fleet.ts";
import {
  currentToolText,
  agentMatches,
  agentName,
  agentNameText,
  agentNames,
  agentSearchFields,
  agentsNow,
  doingWords,
  latestNotes,
  allNotes,
  missionsToday,
  noWorkText,
  quietText,
  conflictText,
  taskLabelText,
  earlierConflictCount,
  missionProgressSummary,
} from "../src/home.ts";
import { normalizeMissions, type Mission, type Missions, type MissionTask } from "../src/missions.ts";
import { fleetContext, heldTask } from "../src/ordering.ts";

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

function attention(fields: Partial<Attention> = {}): Attention {
  return {
    generated_at_ms: NOW,
    pending: [],
    told: [],
    supervisor: null,
    on_own_jobs: [],
    holds: [],
    warnings: [],
    ...fields,
  } as Attention;
}

test("missions today: open work as a row, today's landings and the latest send-back; nothing open folds; closed is counted", () => {
  const rejected = { stage: "gated", verdict: "rejected", at_ms: NOW - 4 * HOUR, took_ms: null } as MissionTask["stages"][number];
  const oldReject = { stage: "gated", verdict: "rejected", at_ms: NOW - 30 * HOUR, took_ms: null } as MissionTask["stages"][number];
  const landedStage = (at: number) => ({ stage: "landed", verdict: null, at_ms: at, took_ms: null }) as MissionTask["stages"][number];
  const model = missionsToday(
    missions([
      mission(6, "Supply PA", [
        task(221, "reported", { updated_at_ms: NOW - 90 * MIN }),
        task(219, "landed", { stages: [rejected, landedStage(NOW - 3 * HOUR)] }),
        task(210, "landed", { stages: [oldReject, landedStage(NOW - 26 * HOUR)] }),
      ]),
      mission(8, "Supply PA · owner work", [task(300, "accepted", { stages: [] })], { gate: null }),
      mission(2, "Done", [], { state: "done" }),
    ]),
    NOW,
  );
  assert.equal(model.rows.length, 1);
  const row = model.rows[0];
  assert.equal(row.name, "Supply PA");
  assert.deepEqual(row.inFlight.map((entry) => [entry.task_id, entry.state]), [[221, "gating"]]);
  assert.equal(row.landedToday, 1, "only the landing in the last 24 h");
  assert.deepEqual(row.lastRejection && [row.lastRejection.task_id, row.lastRejection.verdict], [219, "rejected"]);
  assert.deepEqual(model.quiet.map((entry) => entry.id), [8], "an active mission with nothing open folds");
  assert.equal(model.closed, 1);
});

test("missions today: a paused mission reads paused, as a row or quiet, never idle (objective 099)", () => {
  const pause = { at_ms: NOW - 2 * HOUR, event_id: 77, reason: "owner hold" };
  const ended = { updated_at_ms: NOW - 5 * HOUR, stages: [] };
  const model = missionsToday(
    missions([
      // Work in flight, paused: a row that says so.
      mission(1, "Held work", [task(10, "delivered")], { paused: pause, objectives: { backlog: "/b", resident: "r" } }),
      // Nothing in flight, paused: quiet, paused, no idle time.
      mission(6, "Supply PA", [task(20, "cancelled", ended)], {
        paused: pause,
        objectives: { backlog: "/b", resident: "supply" },
      }),
      // Nothing in flight, not paused: idle as before.
      mission(2, "Idle", [task(30, "cancelled", ended)], { objectives: { backlog: "/b", resident: "two" } }),
      // A row not paused.
      mission(3, "Busy", [task(40, "delivered")]),
    ]),
    NOW,
  );
  const row = (id: number) => model.rows.find((entry) => entry.id === id);
  assert.equal(row(1)?.paused, true, "a paused mission's row");
  assert.equal(row(3)?.paused, false, "a mission not paused");
  const quiet = (id: number) => model.quiet.find((entry) => entry.id === id);
  assert.deepEqual(quiet(6), { id: 6, name: "Supply PA", idle_ms: null, paused: true });
  assert.equal(quiet(2)?.paused, undefined);
  assert.equal(quiet(2)?.idle_ms, 5 * HOUR);
  assert.equal(quietText(model.quiet), "#6 Supply PA (paused), #2 Idle (no work for 5 h)");
  const none = noWorkText(model);
  assert.match(none, /#2 Idle none for/);
  assert.doesNotMatch(none, /#6 /, "a paused mission is not one with no work");
  // Only paused missions quiet: no mission is named for having none.
  assert.equal(noWorkText({ rows: [], quiet: [quiet(6)!], closed: 0 }), "No mission has work open.");
});

test("working now: live agents with a task or a running turn, each by its one name; idle ones fold; ended ones are absent", () => {
  const supply = mission(6, "Supply PA", [
    task(222, "reported", { session_id: "session_worker_objective_222", agent_id: "agent_worker_objective_222" }),
  ]);
  const context = fleetContext(missions([supply]));
  const model = agentsNow(
    [
      agent("session_supervisor", { role: "supervisor", state: "WAITING" }),
      agent("session_worker_objective_222", { state: "WAITING" }),
      agent("session_worker_objective_300", { state: "WORKING", activity: { ...agent("x").activity, current_tool: "Bash", current_tool_summary: "cargo test -p spawn-cli" } }),
      agent("session_worker_objective_100", { live: false, state: "WORKING" }),
    ],
    context,
  );
  assert.deepEqual(
    model.working.map((entry) => [entry.name, entry.doing]),
    [
      ["agent_worker_objective_300", "running Bash · cargo test -p spawn-cli"],
      ["worker · Supply PA T222", "gating"],
    ],
  );
  assert.deepEqual(model.idle.map((entry) => entry.name), ["supervisor"]);
});

test("working now is unchanged: an agent waiting at its prompt on an assigned or a delivered task says so, never in work", () => {
  const supply = mission(6, "Supply PA", [
    task(268, "assigned", { session_id: "session_worker_objective_268", agent_id: "agent_worker_objective_268" }),
    task(269, "delivered", { session_id: "session_worker_objective_269", agent_id: "agent_worker_objective_269" }),
    task(270, "delivered", { session_id: "session_worker_objective_270", agent_id: "agent_worker_objective_270" }),
    task(271, "assigned", { session_id: "session_worker_objective_271", agent_id: "agent_worker_objective_271" }),
  ]);
  const context = fleetContext(missions([supply]));
  const model = agentsNow(
    [
      agent("session_worker_objective_268", { state: "WAITING" }),
      agent("session_worker_objective_269", { state: "WAITING" }),
      agent("session_worker_objective_270", { state: "WORKING" }),
      agent("session_worker_objective_271", { state: "WORKING" }),
    ],
    context,
  );
  assert.deepEqual(
    model.working.map((entry) => [entry.name, entry.doing]),
    [
      ["worker · Supply PA T268", "waiting at its prompt"],
      ["worker · Supply PA T269", "waiting at its prompt"],
      ["worker · Supply PA T270", "working"],
      ["worker · Supply PA T271", "working"],
    ],
  );
  for (const id of [268, 269]) {
    const held = heldTask({ session_id: `session_worker_objective_${id}`, agent_id: `agent_worker_objective_${id}` }, context);
    assert.equal(doingWords(agent(`session_worker_objective_${id}`), held), "waiting at its prompt");
  }
});

test("the Missions card says an assigned task waits for its worker and a delivered one is in work", () => {
  const model = missionsToday(
    missions([
      mission(4, "RSI", [
        task(268, "delivered", { stages: [{ stage: "delivered", verdict: null, at_ms: NOW - 5 * MIN, took_ms: null }] as MissionTask["stages"] }),
        task(272, "assigned"),
        task(273, "revise"),
        task(274, "reported"),
      ]),
    ]),
    NOW,
  );
  assert.deepEqual(
    model.rows[0].inFlight.map((entry) => [entry.task_id, entry.state]),
    [[268, "in work"], [272, "waiting for its worker"], [273, "sent back"], [274, "gating"]],
  );
});

test("the supervisor's notes: at most two from the last 6 hours, the rest counted", () => {
  const note = (hours: number) => ({ text: `${hours} h`, at_ms: NOW - hours * HOUR });
  const view = (notes: Array<{ text: string; at_ms: number }>) =>
    attention({
      supervisor: {
        session_id: "session_supervisor",
        agent_id: "agent_supervisor",
        live: true,
        execution_id: null,
        end_cause: null,
        busy: false,
        turn_ended: true,
        judgement: null,
        question: null,
        for_owner: notes,
        label: null,
        task_title: null,
        mission_name: null,
      },
    });
  const three = latestNotes(view([note(3), note(1), note(2)]), NOW);
  assert.deepEqual(three.shown.map((entry) => entry.text), ["1 h", "2 h"]);
  assert.equal(three.more, 1);
  const old = latestNotes(view([note(8)]), NOW);
  assert.deepEqual(old.shown, []);
  assert.equal(old.more, 1);
  assert.deepEqual(latestNotes(null, NOW), { shown: [], more: 0, earlier: 0, settled: 0 });
});

// The supervisor's five lines of rsi/scenarios/064.sh, oldest first, as
// /api/attention lists them (newest first, with `tasks` and `settled`).
function fiveLines() {
  const line = (minutes: number, text: string, tasks: Array<{ id: number; state: string }>, settled: boolean) => ({
    text,
    at_ms: NOW - minutes * 60_000,
    tasks,
    settled,
  });
  return attention({
    supervisor: {
      session_id: "session_supervisor",
      agent_id: "agent_supervisor",
      live: true,
      execution_id: null,
      end_cause: null,
      busy: false,
      turn_ended: true,
      judgement: null,
      question: null,
      for_owner: [
        line(1, "reports 2, 3 and 4 are still waiting for your review.", [
          { id: 2, state: "accepted" },
          { id: 3, state: "accepted" },
          { id: 4, state: "cancelled" },
        ], true),
        line(2, "task 2 landed; deploying it needs spawn init-db.", [{ id: 2, state: "accepted" }], false),
        line(3, "task #5 waits for your review.", [{ id: 5, state: "reported" }], false),
        line(4, "mission #3 has no backlog yet.", [], false),
        line(5, "deploy main to pick up the new cost page.", [], false),
      ],
      label: null,
      task_title: null,
      mission_name: null,
    },
  });
}

test("Home's card leaves a settled line out: neither shown nor counted in more (objective 064)", () => {
  const notes = latestNotes(fiveLines(), NOW);
  assert.deepEqual(
    notes.shown.map((note) => note.text),
    ["task 2 landed; deploying it needs spawn init-db.", "task #5 waits for your review."],
  );
  assert.equal(notes.more, 2, "the mission #3 and deploy main lines");
  assert.equal(notes.settled, 1);
  // Only a settled line besides those shown: the card still opens onto it.
  const only = latestNotes(
    attention({ supervisor: { ...fiveLines().supervisor!, for_owner: fiveLines().supervisor!.for_owner.slice(0, 2) } }),
    NOW,
  );
  assert.deepEqual(only.shown.map((note) => note.text), ["task 2 landed; deploying it needs spawn init-db."]);
  assert.equal(only.more, 0);
  assert.equal(only.settled, 1);
  // An older server sends no `settled`: every line counts as before.
  const older = latestNotes(
    attention({
      supervisor: {
        ...fiveLines().supervisor!,
        for_owner: fiveLines().supervisor!.for_owner.map(({ text, at_ms }) => ({ text, at_ms }) as never),
      },
    }),
    NOW,
  );
  assert.deepEqual(older.shown.map((note) => note.text), ["reports 2, 3 and 4 are still waiting for your review.", "task 2 landed; deploying it needs spawn init-db."]);
  assert.equal(older.more, 3);
  assert.equal(older.settled, 0);
});

test("the supervisor's full list still shows a settled line, marked settled, with each named task's state (objective 064)", () => {
  assert.deepEqual(allNotes(fiveLines()), [
    {
      text: "reports 2, 3 and 4 are still waiting for your review.",
      at_ms: NOW - 60_000,
      settled: true,
      tasks: "T2 accepted, T3 accepted, T4 cancelled",
      current: true,
    },
    { text: "task 2 landed; deploying it needs spawn init-db.", at_ms: NOW - 120_000, settled: false, tasks: "T2 accepted", current: true },
    { text: "task #5 waits for your review.", at_ms: NOW - 180_000, settled: false, tasks: "T5 reported", current: true },
    { text: "mission #3 has no backlog yet.", at_ms: NOW - 240_000, settled: false, tasks: "", current: true },
    { text: "deploy main to pick up the new cost page.", at_ms: NOW - 300_000, settled: false, tasks: "", current: true },
  ]);
  assert.deepEqual(allNotes(null), []);
});

// rsi/scenarios/078.sh's two blocks as /api/attention lists them: the
// newest (two lines) current, the earlier turn's three lines not.
function twoBlocks() {
  const line = (minutes: number, text: string, tasks: Array<{ id: number; state: string }>, current: boolean, settled = false) => ({
    text,
    at_ms: NOW - minutes * 60_000,
    tasks,
    settled,
    current,
  });
  return attention({
    supervisor: {
      ...fiveLines().supervisor!,
      for_owner: [
        line(1, "My engine needs SPAWN_WORKSPACE set, so I can answer messages #11, #12 and #13.", [], true),
        line(1, "Scenario bb.sh exits 2 on the base (see the gate output for task 3).", [{ id: 3, state: "accepted" }], true),
        line(2, "My engine needs SPAWN_WORKSPACE set, so I can answer messages #11 and #12.", [], false),
        line(2, "If task 5 stays idle, restart it or reassign it.", [{ id: 5, state: "reported" }], false),
        line(2, "The relay names another model for worker 5.", [], false),
        line(3, "reports 2 and 4 wait for your review.", [{ id: 2, state: "accepted" }, { id: 4, state: "cancelled" }], false, true),
      ],
    },
  });
}

test("Home's card shows the newest block alone and counts the earlier turns' lines as earlier (objective 078)", () => {
  const notes = latestNotes(twoBlocks(), NOW);
  assert.deepEqual(
    notes.shown.map((note) => note.text),
    [
      "My engine needs SPAWN_WORKSPACE set, so I can answer messages #11, #12 and #13.",
      "Scenario bb.sh exits 2 on the base (see the gate output for task 3).",
    ],
  );
  assert.equal(notes.more, 0);
  assert.equal(notes.earlier, 3, "the earlier turn's unsettled lines; the settled one is not among them");
  assert.equal(notes.settled, 1);
  // A current line past NOTES_SHOWN or stale is in `more`, never `earlier`.
  const stale = latestNotes(twoBlocks(), NOW + 7 * HOUR);
  assert.deepEqual(stale.shown, []);
  assert.equal(stale.more, 2);
  assert.equal(stale.earlier, 3);
});

test("each line Home's card shows says what became of the tasks it names (objective 078)", () => {
  const shown = latestNotes(twoBlocks(), NOW).shown;
  assert.deepEqual(
    shown.map((note) => note.taskStates),
    ["", "T3 accepted"],
  );
  const many = latestNotes(
    attention({
      supervisor: {
        ...fiveLines().supervisor!,
        for_owner: [{ text: "review T2 and T4", at_ms: NOW, tasks: [{ id: 2, state: "accepted" }, { id: 4, state: "cancelled" }], settled: false, current: true }],
      },
    }),
    NOW,
  );
  assert.equal(many.shown[0]?.taskStates, "T2 accepted, T4 cancelled");
});

test("the full list keeps every line, an earlier turn's marked not current (objective 078)", () => {
  const rows = allNotes(twoBlocks());
  assert.equal(rows.length, 6);
  assert.deepEqual(rows.map((row) => row.current), [true, true, false, false, false, false]);
  assert.equal(rows[1]?.tasks, "T3 accepted");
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

test("home's agents now use the board's unique names", () => {
  const supply = mission(6, "Supply PA", [
    task(222, "working", { session_id: "session_worker_objective_244", agent_id: "agent_worker_objective_244" }),
    task(222, "working", { session_id: "session_worker_objective_239", agent_id: "agent_worker_objective_239" }),
  ]);
  const model = agentsNow([agent("session_worker_objective_244"), agent("session_worker_objective_239")], fleetContext(missions([supply])));
  assert.deepEqual(model.working.map((row) => row.name), ["worker · Supply PA T222 · 239", "worker · Supply PA T222 · 244"]);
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

test("missions today: each task in flight counts its conflict verdicts and says so from two (objective 069)", () => {
  const gated = (verdict: string, hoursAgo: number) =>
    ({ stage: "gated", verdict, at_ms: NOW - hoursAgo * HOUR, took_ms: null }) as MissionTask["stages"][number];
  const reviewed = (verdict: string, hoursAgo: number) =>
    ({ stage: "reviewed", verdict, at_ms: NOW - hoursAgo * HOUR, took_ms: null }) as MissionTask["stages"][number];
  const model = missionsToday(
    missions([
      mission(4, "RSI", [
        task(1, "reported"),
        task(2, "revise", { stages: [gated("conflict", 5)] }),
        task(3, "reported", { stages: [gated("conflict", 6), gated("conflict", 4)] }),
        task(4, "revise", { stages: [gated("conflict", 8), gated("conflict", 6), gated("conflict", 4)] }),
        task(5, "revise", { stages: [gated("rejected", 6), gated("incompatible", 4), gated("conflict", 3)] }),
        task(6, "revise", { stages: [gated("conflict", 6), reviewed("conflict", 4), reviewed("rejected", 3)] }),
        task(7, "landed", { stages: [gated("conflict", 6), gated("conflict", 4), gated("accepted", 3)] }),
      ]),
    ]),
    NOW,
  );
  assert.deepEqual(
    model.rows[0].inFlight.map(({ task_id, conflicts, conflictText }) => [task_id, conflicts, conflictText]),
    [
      [1, 0, null],
      [2, 1, null],
      [3, 2, "sent back 2 times as a conflict"],
      [4, 3, "sent back 3 times as a conflict"],
      [5, 1, null],
      [6, 1, null],
    ],
    "rejected, incompatible and reviewed send-backs do not count; a landed task is not in flight",
  );
});

test("missions today: a task counts its objective's earlier attempts' conflicts too (objective 073)", () => {
  const gated = (verdict: string, hoursAgo: number) =>
    ({ stage: "gated", verdict, at_ms: NOW - hoursAgo * HOUR, took_ms: null }) as MissionTask["stages"][number];
  const made = (hoursAgo: number) => NOW - hoursAgo * HOUR;
  const model = missionsToday(
    missions([
      mission(1, "Backlog", [
        // Objective 1: two earlier attempts with a conflict each, then T3.
        task(1, "cancelled", { objective: 1, created_at_ms: made(30), stages: [gated("conflict", 29)] }),
        task(2, "cancelled", { objective: 1, created_at_ms: made(20), stages: [gated("conflict", 19)] }),
        task(3, "revise", { objective: 1, created_at_ms: made(10), stages: [gated("conflict", 9)] }),
        // Objective 2: an earlier attempt with two; T5 has none of its own.
        task(4, "cancelled", { objective: 2, created_at_ms: made(30), stages: [gated("conflict", 29), gated("conflict", 28)] }),
        task(5, "delivered", { objective: 2, created_at_ms: made(10) }),
        // Objective 4: an earlier attempt without a conflict (rejected).
        task(7, "cancelled", { objective: 4, created_at_ms: made(30), stages: [gated("rejected", 29)] }),
        task(8, "revise", { objective: 4, created_at_ms: made(10), stages: [gated("conflict", 9)] }),
        // Objective 5: T12 is earlier than T13, whose conflicts T12 does not count.
        task(12, "revise", { objective: 5, created_at_ms: made(20), stages: [gated("conflict", 19)] }),
        task(13, "revise", { objective: 5, created_at_ms: made(10), stages: [gated("conflict", 9), gated("conflict", 8)] }),
        // Objective 3 here; mission 2's objective 3 is another objective.
        task(6, "revise", { objective: 3, created_at_ms: made(10), stages: [gated("conflict", 9), gated("conflict", 8)] }),
        // No objective: nothing earlier, whatever other such tasks had.
        task(10, "cancelled", { created_at_ms: made(30), stages: [gated("conflict", 29), gated("conflict", 28)] }),
        task(11, "delivered", { created_at_ms: made(10) }),
      ]),
      mission(2, "Other backlog", [
        task(9, "cancelled", { objective: 3, created_at_ms: made(40), stages: [gated("conflict", 39), gated("conflict", 38)] }),
        task(14, "delivered", { objective: 3, created_at_ms: made(5) }),
      ]),
    ]),
    NOW,
  );
  const rows = (id: number) =>
    model.rows
      .find((row) => row.id === id)!
      .inFlight.map(({ task_id, conflicts, earlierConflicts, conflictText }) => [task_id, conflicts, earlierConflicts, conflictText]);
  assert.deepEqual(rows(1), [
    [3, 1, 2, "sent back 3 times as a conflict, 2 on earlier attempts"],
    [5, 0, 2, "sent back 2 times as a conflict, 2 on earlier attempts"],
    [6, 2, 0, "sent back 2 times as a conflict"],
    [8, 1, 0, null],
    [11, 0, 0, null],
    [12, 1, 0, null],
    [13, 2, 1, "sent back 3 times as a conflict, 1 on earlier attempts"],
  ]);
  // Mission 2's T14 counts its own mission's T9 only.
  assert.deepEqual(rows(2), [[14, 0, 2, "sent back 2 times as a conflict, 2 on earlier attempts"]]);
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

test("tasks made at the same time order by id for their earlier attempts (objective 073)", () => {
  const gated = { stage: "gated", verdict: "conflict", at_ms: NOW - HOUR, took_ms: null } as MissionTask["stages"][number];
  const first = task(20, "cancelled", { objective: 9, stages: [gated] });
  const second = task(21, "revise", { objective: 9, stages: [gated] });
  const backlog = mission(5, "Backlog", [second, first]);
  assert.equal(earlierConflictCount(second, backlog), 1);
  assert.equal(earlierConflictCount(first, backlog), 0);
  const unmade = task(22, "revise", { objective: 9, created_at_ms: null });
  assert.equal(earlierConflictCount(unmade, mission(5, "Backlog", [first, second, unmade])), 0, "no time: before every timed task");
});

test("Home's in-flight line shows the conflict text beside the task's state, in the warning tone", () => {
  const home = readFileSync(new URL("../src/components/home/Home.tsx", import.meta.url), "utf8");
  const start = home.indexOf("shownTasks.map");
  const end = home.indexOf("{hiddenCount > 0", start);
  assert.ok(start >= 0 && end > start, "MissionCompletionCard renders shownTasks");
  const line = home.slice(start, end);
  // Worded in the page's locale from the counts, then shown beside the state.
  assert.match(line, /const conflict = conflictText\(task\.conflicts, task\.earlierConflicts, locale\)/);
  assert.match(line, /\{conflict && \(\s*<span className="[^"]*text-warning[^"]*"[^>]*>\s*\{conflict\}/);
  assert.ok(line.indexOf("{conflict &&") < line.indexOf("taskLabelText(task.state, locale)"), "the text sits beside the state");
});

test("closed mission progress matches between full /api/missions and ?summary=1 payload (PR #285 R3)", () => {
  const fullPayload = {
    missions: [
      {
        id: 42,
        text: "Closed sprint mission",
        state: "done",
        updated_at_ms: NOW - 20 * MIN,
        halted: null,
        paused: false,
        tasks: [1, 2, 3].map((id) => ({
          id,
          task_title: `Task ${id}`,
          state: "landed",
          brief: "Full brief text that summary strips",
          report: "Full report text that summary strips",
          review_note: "LGTM",
          activity: { current_tool: null, jobs: [] },
          last_gate: { verdict: "accepted", reason: "all checks green", at_ms: NOW - id * 10 * MIN },
          stages: [
            { stage: "assigned", verdict: null, at_ms: NOW - 3 * HOUR, took_ms: 1000, details: "bulky" },
            { stage: "gated", verdict: "accepted", at_ms: NOW - id * 10 * MIN - 5000, took_ms: 5000, stdout: "long log" },
            { stage: "landed", verdict: "pass", at_ms: NOW - id * 10 * MIN, took_ms: 200, diff: "big diff" },
          ],
        })),
      },
    ],
    residents: [],
    holds: [],
  };

  // Mirror `answers::summary_board`: keep light SUMMARY_STAGE_FIELDS on closed missions,
  // while nulling brief/report/review_note/last_gate/activity.
  const summaryPayload = {
    ...fullPayload,
    missions: fullPayload.missions.map((m) => ({
      ...m,
      tasks: m.tasks.map((t) => ({
        ...t,
        brief: null,
        report: null,
        review_note: null,
        activity: null,
        last_gate: null,
        stages: t.stages.map(({ stage, verdict, at_ms, took_ms }) => ({
          stage,
          verdict,
          at_ms,
          took_ms,
        })),
      })),
    })),
  };

  const full = missionProgressSummary(normalizeMissions(fullPayload), NOW);
  const summary = missionProgressSummary(normalizeMissions(summaryPayload), NOW);

  assert.equal(full.closedMissions, 1);
  assert.deepEqual(summary, full);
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
