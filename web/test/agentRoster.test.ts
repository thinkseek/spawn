import "./harness/tsxLoader.ts";

import assert from "node:assert/strict";
import { test } from "node:test";

import { agentRoster, matchAgentTerminal, noTerminalPicked, terminalsReadState, workspaceMatchesAgent, isSyntheticGhostAgent, compareTerminalListOrder, type FleetRead } from "../src/agentRoster.ts";
import { reduceDiscovery, classifyAgentHttpError, type AgentDiscoveryState } from "../src/agentRuntime.ts";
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
    remote: null,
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

/** The fleet poll answered with `agents`. */
const read = (agents: readonly FleetAgent[] | null): FleetRead => ({ agents, error: null, checkedAt: agents && T });

const sessions = (roster: ReturnType<typeof agentRoster>) => (roster.agents ?? []).map((entry) => entry.agent.session_id);

test("a control plane with no terminals of its own lists every agent, the exited ones on request", () => {
  const live = agentRoster(read(FLEET), [], false, "en");
  assert.deepEqual(sessions(live), [
    "session_supervisor",
    "session_resident_flake",
    "session_resident_rsi",
    "session_worker_tests_599",
  ]);
  assert.equal(live.exitedHidden, 2);
  assert.ok(live.agents?.every((entry) => entry.terminal === null));
  assert.deepEqual(live.terminals, []);

  const all = agentRoster(read(FLEET), [], true, "en");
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
  const roster = agentRoster(read(null), terminals, false, "en");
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

  const live = agentRoster(read(FLEET), terminals, false, "en");
  assert.equal(live.agents?.[0].terminal, current);
  assert.ok(live.agents?.slice(1).every((entry) => entry.terminal === null));
  // Only the terminal a row opens leaves the terminal list: the session's
  // earlier one stays there, openable.
  assert.deepEqual(live.terminals, [old, external, orphan]);

  const all = agentRoster(read(FLEET), terminals, true, "en");
  const docs = all.agents?.find((entry) => entry.agent.session_id === "session_worker_docs_590");
  assert.equal(docs?.terminal, orphan, "its status says ended, its terminal says live: both are shown");
  assert.deepEqual(all.terminals, [old, external]);
});

test("the filter narrows agents by session or agent id, and counts the exited ones it hides", () => {
  assert.deepEqual(sessions(agentRoster(read(FLEET), [], false, "en", "RESIDENT")), [
    "session_resident_flake",
    "session_resident_rsi",
  ]);
  const workers = agentRoster(read(FLEET), [], false, "en", "agent_worker");
  assert.deepEqual(sessions(workers), ["session_worker_tests_599"]);
  assert.equal(workers.exitedHidden, 2);
  assert.deepEqual(sessions(agentRoster(read(FLEET), [], true, "en", "docs")), ["session_worker_docs_590"]);
});

test("with Include exited, a session's earlier terminals stay listed beside the one its row opens", () => {
  // PR #353 review: an exited terminal and its live successor of one
  // session; the roster linked the live one and dropped both addresses.
  const earlier = terminal("spawn:t1", "session_worker_docs_590", false);
  const successor = terminal("spawn:t9", "session_worker_docs_590");
  const all = agentRoster(read(FLEET), [earlier, successor], true, "en");
  const docs = all.agents?.find((entry) => entry.agent.session_id === "session_worker_docs_590");
  assert.equal(docs?.terminal, successor);
  assert.deepEqual(all.terminals, [earlier]);
});

test("a failed fleet read says why and how old the list is, never that it is still reading", () => {
  // Never read: the failure, no list.
  const never = agentRoster({ agents: null, error: "HTTP 500: relation spawn_x does not exist", checkedAt: null }, [], false, "en");
  assert.equal(never.agents, null);
  assert.deepEqual(never.agentsRead, { kind: "failed", why: "Could not read the agents from the server", lastReadAtMs: null, shown: false });
  // Read once, then failed: the last list stays, marked with its time.
  const stale = agentRoster({ agents: FLEET, error: "HTTP 502", checkedAt: T - 60_000 }, [], false, "en");
  assert.equal(stale.agents?.length, 4);
  assert.deepEqual(stale.agentsRead, { kind: "failed", why: "Could not read the agents from the server", lastReadAtMs: T - 60_000, shown: true });
  assert.deepEqual(agentRoster(read(null), [], false, "en").agentsRead, { kind: "reading" });
  assert.deepEqual(agentRoster(read(FLEET), [], false, "en").agentsRead, { kind: "read" });
});

test("a failed terminal discovery is a failure with its reason and age, never an empty host", () => {
  // PR #353 review: a discovery 503 read as "No terminals on this host".
  let discovery: AgentDiscoveryState = { kind: "loading", includeAll: false };
  const fail = (status: number | null) =>
    reduceDiscovery(discovery, {
      type: "fetch_failed",
      includeAll: false,
      error: classifyAgentHttpError(status, "herdr-core: connection refused", "read"),
    });
  discovery = fail(503);
  assert.deepEqual(terminalsReadState(discovery, "en"), {
    kind: "failed",
    why: "This host's terminal service is not answering",
    lastReadAtMs: null,
    shown: false,
  });
  discovery = reduceDiscovery(discovery, { type: "fetch_succeeded", includeAll: false, agents: [], nowMs: T });
  assert.deepEqual(terminalsReadState(discovery, "en"), { kind: "read" }, "only now may it say empty");
  discovery = fail(null);
  assert.deepEqual(terminalsReadState(discovery, "en"), {
    kind: "failed",
    why: "Cannot reach the server to list this host's terminals",
    lastReadAtMs: T,
    shown: true,
  });
  discovery = fail(500);
  const failed = terminalsReadState(discovery, "zh");
  assert.equal(failed.kind, "failed");
  assert.ok(failed.kind === "failed" && failed.lastReadAtMs === T, "its age carries over consecutive failures");
  assert.ok(failed.kind === "failed" && !failed.why.includes("connection refused"), "never the server's text");
});

test("a failed read again of the same list keeps when it was last read", () => {
  // PR #353 review round 2: a retry's start erased the last read time.
  let discovery: AgentDiscoveryState = { kind: "loading", includeAll: false };
  discovery = reduceDiscovery(discovery, { type: "fetch_succeeded", includeAll: false, agents: [], nowMs: T });
  const fail = () =>
    reduceDiscovery(discovery, {
      type: "fetch_failed",
      includeAll: false,
      error: classifyAgentHttpError(503, "down", "read"),
    });
  discovery = fail();
  discovery = reduceDiscovery(discovery, { type: "fetch_started", includeAll: false });
  assert.deepEqual(terminalsReadState(discovery, "en"), {
    kind: "failed",
    why: "This host's terminal service is not answering",
    lastReadAtMs: T,
    shown: true,
  }, "the retry under way keeps the failure and its age");
  discovery = fail();
  assert.equal(terminalsReadState(discovery, "en").kind === "failed" && (terminalsReadState(discovery, "en") as { lastReadAtMs: number | null }).lastReadAtMs, T);
  // Another list (含已退出) is read afresh.
  assert.deepEqual(reduceDiscovery(discovery, { type: "fetch_started", includeAll: true }), { kind: "loading", includeAll: true });
});

test("the terminal pane never restates the list: pick a terminal, or open an agent's details", () => {
  // PR #353 round 3 review: an empty host said "No terminals on this host"
  // in the list and in the pane; the pane's hint said input needs the
  // worker's host, while the agent's details queue a message for it.
  assert.equal(noTerminalPicked(true, "en").title, "Pick a terminal");
  const none = noTerminalPicked(false, "en");
  assert.equal(none.title, "Open an agent on the left for its details");
  assert.match(none.hint, /its details take a message for it/);
  assert.doesNotMatch(`${none.title} ${none.hint}`, /No terminals|input (is|are) only|only .*input/i);
  for (const locale of ["zh", "en"] as const) {
    const words = noTerminalPicked(false, locale);
    assert.doesNotMatch(`${words.title}${words.hint}`, /没有终端|No terminals/);
  }
});

test("a refusal after a read hides the list and keeps when it was last read", () => {
  // PR #353 round 3 review: a 401 or 403 after a successful read said
  // "never read yet"; a 403 for an external terminal kept the old rows.
  for (const [status, detail] of [
    [401, "unauthorized"],
    [403, "read-only viewer"],
    [403, "forbidden: external terminal"],
  ] as const) {
    let discovery: AgentDiscoveryState = { kind: "loading", includeAll: false };
    discovery = reduceDiscovery(discovery, { type: "fetch_succeeded", includeAll: false, agents: [], nowMs: T });
    const refuse = () =>
      reduceDiscovery(discovery, {
        type: "fetch_failed",
        includeAll: false,
        error: classifyAgentHttpError(status, detail, "read"),
      });
    discovery = refuse();
    assert.ok(discovery.kind === "unauthorized" || discovery.kind === "forbidden", `${status} ${detail}: ${discovery.kind}`);
    const read = terminalsReadState(discovery, "en");
    assert.deepEqual(read, {
      kind: "failed",
      why: "Not allowed to list this host's terminals",
      lastReadAtMs: T,
      shown: false,
    }, `${status} ${detail}`);
    // A retry that is refused again keeps it.
    discovery = reduceDiscovery(discovery, { type: "fetch_started", includeAll: false });
    discovery = refuse();
    assert.equal((terminalsReadState(discovery, "en") as { lastReadAtMs: number | null }).lastReadAtMs, T);
  }
});

test("matchAgentTerminal matches remote federated spawn_managed terminals and prefers live over exited", () => {
  const ext = terminal("orb/ext1", null, true);
  const exitedSup = { ...terminal("orb/t1", "session_supervisor", false), machine: "orb" };
  const liveSup = { ...terminal("orb/t2", "session_supervisor", true), machine: "orb" };
  assert.equal(matchAgentTerminal([ext, exitedSup, liveSup], "session_supervisor"), liveSup);
  assert.equal(matchAgentTerminal([ext, exitedSup], "session_supervisor"), exitedSup);
  assert.equal(matchAgentTerminal([ext], "session_supervisor"), null);
});

/** The live fleet shape of 2026-12-06: the spawn-loop's supervisor terminal
 * is labelled with the loop owner `"spawn"` (not the ledger session
 * `session_supervisor`), named `spawn-exec_20`, and its workspace carries
 * the agent id. Tier 1 (owner session) misses; tiers 2/3 must match. */
function loopSupervisorTerminal(overrides: Partial<DiscoveredTerminal> = {}): DiscoveredTerminal {
  return {
    address: "orb/t2x",
    machine: "orb",
    name: "spawn-exec_20",
    origin: {
      kind: "spawn_managed",
      owner_session: "spawn",
      terminal_name: "spawn-exec_20",
      workspace: "agent_supervisor:/home/tiger/spawn-ws/agent_supervisor",
    },
    state: { state: "live", pid: 90210 },
    cwd: "/home/tiger/spawn-ws/agent_supervisor",
    title: "spawn-exec_20",
    argv: ["claude"],
    labels: {
      "spawn.carrier": "herdr",
      "spawn.control": "interactive",
      "spawn_workspace": "agent_supervisor:/home/tiger/spawn-ws/agent_supervisor",
    },
    cols: 120,
    rows: 32,
    agent: "claude",
    agent_status: "idle",
    turn: 3,
    keep: true,
    ...overrides,
  };
}

test("workspaceMatchesAgent recognizes the spawn workspace shapes", () => {
  assert.equal(workspaceMatchesAgent("agent_supervisor", "agent_supervisor"), true);
  assert.equal(
    workspaceMatchesAgent("agent_supervisor:/home/tiger/ws/agent_supervisor", "agent_supervisor"),
    true,
  );
  assert.equal(workspaceMatchesAgent("/data01/ws/agent_resident_rsi", "agent_resident_rsi"), true);
  assert.equal(workspaceMatchesAgent("/data01/ws/agent_resident_rsi:sub", "agent_resident_rsi"), true);
  assert.equal(workspaceMatchesAgent("agent_worker_7:/x", "agent_worker_7"), true);
  assert.equal(workspaceMatchesAgent("agent_other:/x", "agent_supervisor"), false);
  assert.equal(workspaceMatchesAgent(null, "agent_supervisor"), false);
  assert.equal(workspaceMatchesAgent("", "agent_supervisor"), false);
});

test("matchAgentTerminal connects the loop supervisor via execution name and workspace tiers", () => {
  const live = loopSupervisorTerminal();
  const ghostProc: DiscoveredTerminal = {
    ...terminal("proc/1234", null, true),
    address: "proc/1234",
    origin: { kind: "external" },
    labels: { "spawn.carrier": "process", "spawn.control": "observe_only" },
  };
  const terminals = [ghostProc, live];
  const sup = agent("session_supervisor", { kind: "idle", since_ms: T - 60_000 });
  // The fixture agent() derives agent_id from the session and exec id from
  // the session length; pin the production execution id.
  const supFull: FleetAgent = { ...sup, agent_id: "agent_supervisor", execution_id: "exec_20" };

  // Full agent target (what agentRoster and AgentDetail now pass).
  assert.equal(matchAgentTerminal(terminals, supFull), live);
  // A target carrying only ids works too.
  assert.equal(
    matchAgentTerminal(terminals, {
      session_id: "session_supervisor",
      agent_id: "agent_supervisor",
      execution_id: "exec_20",
    }),
    live,
  );
  // The AgentDetail embedded panel passes the prescribed camelCase object
  // `{ sessionId, agentId, executionId }`; the ledger session id is not the
  // loop owner label ("spawn"), so tiers 2/3 (execution name, workspace)
  // still land the exact terminal.
  assert.equal(
    matchAgentTerminal(terminals, {
      sessionId: "session_supervisor",
      agentId: "agent_supervisor",
      executionId: "exec_20",
    }),
    live,
  );
  // Tier 2 also accepts the bare terminal name equal to the execution id.
  const bareName = loopSupervisorTerminal({
    origin: { kind: "spawn_managed", owner_session: "spawn", terminal_name: "exec_20", workspace: null },
    labels: {},
  });
  assert.equal(matchAgentTerminal([bareName], supFull), bareName);
  // Workspace-only match when the terminal name is unrelated.
  const wsOnly = loopSupervisorTerminal({
    origin: { kind: "spawn_managed", owner_session: "spawn", terminal_name: "spawn-other", workspace: "agent_supervisor:/ws/agent_supervisor" },
  });
  assert.equal(
    matchAgentTerminal([wsOnly], { session_id: "session_supervisor", agent_id: "agent_supervisor" }),
    wsOnly,
  );
  // camelCase keys with no execution id fall through to the workspace tier.
  assert.equal(
    matchAgentTerminal([wsOnly], { sessionId: "session_supervisor", agentId: "agent_supervisor" }),
    wsOnly,
  );
  // The old string-only call (session id) no longer matches the loop label;
  // callers must pass the full agent for the new fleet shape.
  assert.equal(matchAgentTerminal(terminals, "session_supervisor"), null);
});

test("within a tier the live candidate wins over an exited one", () => {
  const exited = loopSupervisorTerminal({
    address: "orb/t1x",
    state: { state: "exited", cause: { kind: "code", code: 0 } },
  });
  const live = loopSupervisorTerminal({ address: "orb/t2x" });
  const sup: FleetAgent = {
    ...agent("session_supervisor", { kind: "idle", since_ms: T }),
    agent_id: "agent_supervisor",
    execution_id: "exec_20",
  };
  assert.equal(matchAgentTerminal([exited, live], sup), live);
  assert.equal(matchAgentTerminal([exited], sup), exited);
});

test("synthetic never_started agent_term_ ghosts are filtered from the roster", () => {
  const ghost: FleetAgent = {
    ...agent("session_term_n252_agent-e645f_2e5c874c4dfd8834", {
      kind: "ended",
      at_ms: null,
      end: { how: "never_started" },
    }),
    agent_id: "agent_term_n252_agent-e645f_2e5c874c4dfd8834",
  };
  const real = agent("session_supervisor", { kind: "idle", since_ms: T });
  assert.equal(isSyntheticGhostAgent(ghost), true);
  assert.equal(isSyntheticGhostAgent(real), false);
  // A prefixed row that really ran and ended another way is kept.
  const realTerm = {
    ...ghost,
    status: { kind: "ended", at_ms: T - 60_000, end: { how: "exited", code: 0 } },
  } as FleetAgent;
  assert.equal(isSyntheticGhostAgent(realTerm), false);

  const roster = agentRoster(read([real, ghost]), [], false, "en");
  assert.deepEqual(sessions(roster), ["session_supervisor"]);
  assert.equal(roster.exitedHidden, 0, "the ghost is removed, not counted as a hidden exited agent");
  // Even with Include exited the ghost never appears.
  const all = agentRoster(read([real, ghost]), [], true, "en");
  assert.deepEqual(sessions(all), ["session_supervisor"]);
});

test("terminal list ordering puts controllable live carriers before observe-only proc rows", () => {
  const interactiveLive = loopSupervisorTerminal();
  const observeLive: DiscoveredTerminal = {
    ...terminal("proc/99", null, true),
    address: "proc/99",
    origin: { kind: "external" },
    labels: { "spawn.carrier": "process", "spawn.control": "observe_only" },
  };
  const interactiveExited = loopSupervisorTerminal({
    address: "spawn-exec_1",
    state: { state: "exited", cause: { kind: "stopped" } },
  });
  const observeExited: DiscoveredTerminal = {
    ...observeLive,
    address: "proc/100",
    state: { state: "exited", cause: { kind: "code", code: 1 } },
  };
  const ordered = [observeExited, interactiveExited, observeLive, interactiveLive].sort(
    compareTerminalListOrder,
  );
  assert.deepEqual(
    ordered.map((t) => t.address),
    ["orb/t2x", "spawn-exec_1", "proc/99", "proc/100"],
  );
});

// #748: a queued remote work thread is an active agent the roster lists by
// default (it is not `ended`), carries its remote descriptor, and the fleet
// normalizer keeps the node/task/job fields.
test("a queued remote worker is listed as active with its remote descriptor", async () => {
  const { normalizeFleet } = await import("../src/fleet.ts");
  const queued = agent("session_agent_worker_green_95", { kind: "queued", since_ms: T - 30_000 });
  queued.agent_id = "agent_worker_main_green_reflink_95";
  queued.remote = {
    job_id: "agent-748-worker-02",
    state: "queued",
    node: null,
    node_id: null,
    engine: "claude",
    model: "claude-opus-5-5",
    mission_id: 1,
    task_id: 95,
    mission_name: "Green reflink: batch",
    task_title: "Green reflink worker",
    task_state: "assigned",
    task_kind: "ephemeral",
    resident_name: null,
    leased_at_ms: null,
    enqueued_at_ms: T - 30_000,
    lease_expires_ms: null,
    queue_deadline_ms: null,
    since_ms: T - 30_000,
  };
  const fleet: FleetRead = { agents: [queued], error: null, checkedAt: T };
  const roster = agentRoster(fleet, [], false, "zh");
  assert.equal(roster.agents?.length, 1);
  assert.equal(roster.exitedHidden, 0);
  assert.equal(roster.agents?.[0].agent.status?.kind, "queued");
  assert.equal(roster.agents?.[0].agent.remote?.task_id, 95);

  const normalized = normalizeFleet({
    agents: [
      {
        session_id: "session_resident_langlogic",
        agent_id: "agent_resident_langlogic",
        status: { kind: "working", since_ms: T - 120_000 },
        remote: {
          job_id: "agent-2f61",
          state: "leased",
          node: "n252",
          engine: "claude",
          model: "claude-opus-5-5",
          mission_id: 5,
          task_id: 97,
          mission_name: "Langlogic",
          task_title: "Ship live visibility",
          resident_name: "langlogic",
        },
      },
    ],
  });
  const remote = normalized.agents[0]?.remote;
  assert.equal(remote?.state, "leased");
  assert.equal(remote?.node, "n252");
  assert.equal(remote?.resident_name, "langlogic");
  assert.equal(normalized.agents[0]?.status?.kind, "working");

  // Remote spawn-node terminal matched via `spawn_job_id` label even when
  // `origin.kind === "external"` or `execution_id` is `exec_<job_id>`.
  const remoteTerm: DiscoveredTerminal = {
    ...terminal("n252/t60", null, true),
    machine: "n252",
    name: "t60",
    labels: { spawn_job_id: "agent-2f61", spawn_terminal: "t60" },
  };
  assert.equal(
    matchAgentTerminal([remoteTerm], { session_id: "session_resident_langlogic", execution_id: "exec_agent-2f61" }),
    remoteTerm,
  );
  assert.equal(matchAgentTerminal([remoteTerm], normalized.agents[0]!), remoteTerm);
});
