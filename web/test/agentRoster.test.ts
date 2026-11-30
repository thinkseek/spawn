import assert from "node:assert/strict";
import { test } from "node:test";

import { agentRoster } from "../src/agentRoster.ts";
import type { DiscoveredTerminal } from "../src/agentRuntime.ts";
import type { AgentStatus } from "../src/agentStatus.ts";
import type { FleetAgent } from "../src/fleet.ts";

const T = 1_796_050_000_000;

function agent(session: string, status: AgentStatus): FleetAgent {
  return {
    label: null,
    task_title: null,
    mission_name: null,
    session_id: session,
    agent_id: session.replace(/^session_/, "agent_"),
    role: session === "session_supervisor" ? "supervisor" : "worker",
    role_rank: session === "session_supervisor" ? 0 : 1,
    engine: "claude",
    live: status.kind !== "ended",
    execution_id: `exec_${session.length}`,
    started_at_ms: T - 3_600_000,
    ended_at_ms: status.kind === "ended" ? status.at_ms : null,
    state: "WAITING",
    state_since_ms: null,
    attention: false,
    judged_at_ms: null,
    task: null,
    judgement: null,
    status,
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
}

function terminal(address: string, owner: string | null, live = true): DiscoveredTerminal {
  return {
    address,
    machine: null,
    name: `worker-${address}`,
    origin:
      owner === null
        ? { kind: "external" }
        : { kind: "spawn_managed", owner_session: owner, terminal_name: `spawn-${address}`, workspace: "/repo" },
    state: live ? { state: "live", pid: 4242 } : { state: "exited", cause: { kind: "code", code: 0 } },
    cwd: "/repo",
    title: "shell",
    argv: ["claude"],
    labels: {},
    cols: 80,
    rows: 24,
    agent: "claude",
    agent_status: "idle",
    turn: 0,
    keep: false,
  };
}

/** The fleet of 2026-11-30 as GCP's `/api/fleet` has it, in the board's
 * order: four agents running, two ended. */
const FLEET = [
  agent("session_supervisor", { kind: "idle", since_ms: T - 98 * 60_000 }),
  agent("session_resident_flake", { kind: "idle", since_ms: T - 95 * 60_000 }),
  agent("session_resident_rsi", { kind: "unreachable", since_ms: T - 3_600_000 }),
  agent("session_worker_tests_599", { kind: "working", since_ms: T - 60_000 }),
  agent("session_worker_docs_590", { kind: "ended", at_ms: T - 86_400_000, end: { how: "stopped" } }),
  agent("session_worker_old_12", { kind: "ended", at_ms: null, end: { how: "never_started" } }),
];

const sessions = (roster: ReturnType<typeof agentRoster>) => (roster.agents ?? []).map((entry) => entry.agent.session_id);

test("a control plane with no terminals of its own lists every agent, the exited ones on request", () => {
  const live = agentRoster(FLEET, [], false);
  assert.deepEqual(sessions(live), [
    "session_supervisor",
    "session_resident_flake",
    "session_resident_rsi",
    "session_worker_tests_599",
  ]);
  assert.equal(live.exitedHidden, 2);
  assert.ok(live.agents?.every((entry) => entry.terminal === null));
  assert.deepEqual(live.terminals, []);

  const all = agentRoster(FLEET, [], true);
  assert.deepEqual(sessions(all), FLEET.map((entry) => entry.session_id));
  assert.equal(all.exitedHidden, 0);
  // Each keeps the status the server derived, and nothing else stands in.
  assert.deepEqual(
    all.agents?.map((entry) => entry.agent.status?.kind),
    ["idle", "idle", "unreachable", "working", "ended", "ended"],
  );
});

test("the fleet unread yet lists no agent, and this host's terminals all stay listed", () => {
  const terminals = [terminal("spawn:t1", "session_supervisor"), terminal("other:t2", null)];
  const roster = agentRoster(null, terminals, false);
  assert.equal(roster.agents, null);
  assert.equal(roster.exitedHidden, 0);
  assert.deepEqual(roster.terminals, terminals);
});

test("an agent carries this host's terminal of its session, the live one first; the rest stay terminals", () => {
  const old = terminal("spawn:t1", "session_supervisor", false);
  const current = terminal("spawn:t8", "session_supervisor");
  const external = terminal("other:t3", null);
  // An engine the records say ended but whose terminal still runs here (the
  // orphans of 2026-11-29): listed as a terminal until exited agents show.
  const orphan = terminal("spawn:t5", "session_worker_docs_590");
  const terminals = [old, current, external, orphan];

  const live = agentRoster(FLEET, terminals, false);
  assert.equal(live.agents?.[0].terminal, current);
  assert.ok(live.agents?.slice(1).every((entry) => entry.terminal === null));
  assert.deepEqual(live.terminals, [external, orphan]);

  const all = agentRoster(FLEET, terminals, true);
  const docs = all.agents?.find((entry) => entry.agent.session_id === "session_worker_docs_590");
  assert.equal(docs?.terminal, orphan, "its status says ended, its terminal says live: both are shown");
  assert.deepEqual(all.terminals, [external]);
});

test("the filter narrows agents by session or agent id, and counts the exited ones it hides", () => {
  assert.deepEqual(sessions(agentRoster(FLEET, [], false, "RESIDENT")), [
    "session_resident_flake",
    "session_resident_rsi",
  ]);
  const workers = agentRoster(FLEET, [], false, "agent_worker");
  assert.deepEqual(sessions(workers), ["session_worker_tests_599"]);
  assert.equal(workers.exitedHidden, 2);
  assert.deepEqual(sessions(agentRoster(FLEET, [], true, "docs")), ["session_worker_docs_590"]);
});
