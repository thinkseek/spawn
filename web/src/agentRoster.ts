// The Agents page's list (`#/agents`): every agent the log holds
// (`/api/fleet`, each with its one closed status, agentStatus.ts), with this
// host's terminal of it when there is one, then this host's other
// terminals. The list never rests on terminals: a control plane that has
// none (GCP) still lists every agent, its status read from the factory
// host's records and its Bridge's lock in the database, never from a
// socket here.
//
// Pure: no runtime imports, so `node --test` loads it as it is
// (test/agentRoster.test.ts).

import type { AgentDiscoveryState, DiscoveredTerminal } from "./agentRuntime.ts";
import type { FleetAgent } from "./fleet.ts";
import { tr, type Locale } from "./i18n.ts";

/** One agent of the list. */
export interface RosterAgent {
  agent: FleetAgent;
  /** This host's terminal of it (its `spawn_owner` label names the
   * session): the live one, else the first; null on a host that runs none
   * of it. */
  terminal: DiscoveredTerminal | null;
}

/** How a list's read stands: under way (nothing read yet), read, or failed
 * (why, in plain words, never the server's text; when it was last read,
 * null when never; and whether what that read gave is still shown, marked
 * old, or hidden, as after a refusal). Only a read list may say it is
 * empty. */
export type ReadState =
  | { kind: "reading" }
  | { kind: "read" }
  | { kind: "failed"; why: string; lastReadAtMs: number | null; shown: boolean };

/** The fleet poll (`/api/fleet`) as the list reads it: its agents (null
 * until read), its error, and when it last answered. */
export interface FleetRead {
  agents: readonly FleetAgent[] | null;
  error: string | null;
  checkedAt: number | null;
}

export interface Roster {
  /** The agents shown, in the board's order (the supervisor first): all
   * but the ended ones, unless exited ones are asked for; null until the
   * fleet is read. */
  agents: RosterAgent[] | null;
  /** How the fleet's read stands. */
  agentsRead: ReadState;
  /** How many ended agents are left out. */
  exitedHidden: number;
  /** This host's terminals not attached to a listed agent: external ones,
   * Spawn's of a session not shown, and a shown session's other (older)
   * terminals. */
  terminals: DiscoveredTerminal[];
}

/** Whether an agent's engine is gone for good: its status is `ended`. */
export function exited(agent: FleetAgent): boolean {
  return agent.status?.kind === "ended";
}

/** A target to match a terminal against: a bare session id (the old call
 * shape), or the full fleet agent with its session, agent and execution
 * ids. The full object is what makes the spawn-loop terminals match: their
 * `origin.owner_session` is the loop label (`"spawn"`), not the ledger
 * session id, so the execution name and the workspace/agent labels carry
 * the match. Both snake_case (the wire `FleetAgent`) and camelCase
 * (`{ sessionId, agentId, executionId }`, e.g. the AgentDetail call) keys
 * are accepted. */
export type AgentTerminalTarget =
  | string
  | {
      session_id?: string;
      sessionId?: string;
      agent_id?: string | null;
      agentId?: string | null;
      execution_id?: string | null;
      executionId?: string | null;
      remote?: { job_id?: string | null } | null;
    };

interface NormalizedTarget {
  sessionId: string;
  agentId: string | null;
  executionId: string | null;
}

function normalizeTarget(target: AgentTerminalTarget): NormalizedTarget {
  if (typeof target === "string") {
    return { sessionId: target, agentId: null, executionId: null };
  }
  const remoteJobId = target.remote?.job_id ?? null;
  return {
    sessionId: target.session_id ?? target.sessionId ?? "",
    agentId: target.agent_id ?? target.agentId ?? null,
    executionId:
      target.execution_id ??
      target.executionId ??
      (remoteJobId ? `exec_${remoteJobId}` : null),
  };
}

/** Whether a terminal workspace names an agent: the workspace is exactly the
 * agent id, starts with `<agentId>:` (the Spawn workspace shape
 * `agent_supervisor:/path/to/ws/agent_supervisor`), ends with `/<agentId>`,
 * or contains `/<agentId>:`. */
export function workspaceMatchesAgent(workspace: string | null | undefined, agentId: string): boolean {
  if (!workspace || !agentId) return false;
  return (
    workspace === agentId ||
    workspace.startsWith(`${agentId}:`) ||
    workspace.endsWith(`/${agentId}`) ||
    workspace.includes(`/${agentId}:`)
  );
}

function isLiveTerminal(terminal: DiscoveredTerminal): boolean {
  return terminal.state.state === "live";
}

/** Pick the live candidate of a tier, else its first candidate. */
function pickCandidate(candidates: readonly DiscoveredTerminal[]): DiscoveredTerminal | null {
  return candidates.find(isLiveTerminal) ?? candidates[0] ?? null;
}

/** Pick an agent's owning terminal from `/api/agents`.
 *
 * Three match tiers, strongest first; within each tier a live terminal is
 * preferred over an exited one:
 * 1. the Spawn origin's `owner_session` is the agent's session id (the
 *    classic ledger-session ownership);
 * 2. the terminal name names the execution — the bare execution id
 *    (`exec_20`) or Spawn's terminal name (`spawn-exec_20`);
 * 3. the origin workspace or the `spawn_workspace` label names the agent
 *    (`agent_supervisor:/…/ws/agent_supervisor`).
 *
 * Tier 2/3 are what match the live `spawn-loop` terminals of the 2026-12
 * fleet, whose `owner_session` is the loop label `"spawn"` rather than the
 * ledger session (`session_supervisor`). */
export function matchAgentTerminal(
  terminals: readonly DiscoveredTerminal[],
  target: AgentTerminalTarget,
): DiscoveredTerminal | null {
  const { sessionId, agentId, executionId } = normalizeTarget(target);
  const managed = terminals.filter(
    (terminal) =>
      terminal.origin.kind === "spawn_managed" || Boolean(terminal.labels?.["spawn_job_id"]),
  );

  const byOwnerSession = pickCandidate(
    managed.filter(
      (terminal) =>
        terminal.origin.kind === "spawn_managed" && terminal.origin.owner_session === sessionId,
    ),
  );
  if (byOwnerSession) return byOwnerSession;

  if (executionId) {
    const bareJobId = executionId.replace(/^exec_/, "");
    const byExecution = pickCandidate(
      managed.filter((terminal) => {
        const termName =
          terminal.origin.kind === "spawn_managed"
            ? terminal.origin.terminal_name
            : (terminal.labels?.["spawn_terminal"] ?? terminal.name);
        const jobId = terminal.labels?.["spawn_job_id"];
        return (
          termName === executionId ||
          termName === `spawn-${executionId}` ||
          termName === bareJobId ||
          (Boolean(jobId) && jobId === bareJobId)
        );
      }),
    );
    if (byExecution) return byExecution;
  }

  if (agentId) {
    const byWorkspace = pickCandidate(
      managed.filter(
        (terminal) =>
          (terminal.origin.kind === "spawn_managed" &&
            workspaceMatchesAgent(terminal.origin.workspace, agentId)) ||
          workspaceMatchesAgent(terminal.labels?.["spawn_workspace"], agentId),
      ),
    );
    if (byWorkspace) return byWorkspace;
  }

  return null;
}

/** A synthetic remote-terminal projection ghost that never started: the
 * server already filters these from `/api/fleet`
 * (`agent_status::filter_synthetic_ghosts`); this is the defensive web-side
 * guard for cached or older answers. A prefixed row with a real execution
 * (any other status) is a real agent and stays. */
export function isSyntheticGhostAgent(agent: FleetAgent): boolean {
  const synthetic =
    agent.agent_id.startsWith("agent_term_") || agent.session_id.startsWith("session_term_");
  return (
    synthetic &&
    agent.status?.kind === "ended" &&
    agent.status.end?.how === "never_started"
  );
}

/** Sidebar ordering rank for a discovered terminal: controllable live
 * Herdr/PTY carriers first, then controllable exited, then observe-only
 * (`spawn.control=observe_only`, e.g. bare `proc-*`) carriers. Lower ranks
 * sort first; ties keep discovery order (stable sort). */
export function terminalListRank(terminal: DiscoveredTerminal): number {
  const observeOnly = terminal.labels?.["spawn.control"] === "observe_only";
  const live = terminal.state.state === "live";
  if (!observeOnly && live) return 0;
  if (!observeOnly) return 1;
  if (live) return 2;
  return 3;
}

/** Stable comparator putting controllable terminals before observe-only. */
export function compareTerminalListOrder(a: DiscoveredTerminal, b: DiscoveredTerminal): number {
  return terminalListRank(a) - terminalListRank(b);
}

/** How the fleet's read stands ([`FleetRead`]). */
export function fleetReadState(fleet: FleetRead, locale: Locale): ReadState {
  if (fleet.error === null) return fleet.agents === null ? { kind: "reading" } : { kind: "read" };
  return {
    kind: "failed",
    why: tr(locale, "读不到服务器上的智能体记录", "Could not read the agents from the server"),
    lastReadAtMs: fleet.agents === null ? null : fleet.checkedAt,
    shown: fleet.agents !== null,
  };
}

/** How this host's terminal discovery (`GET /api/agents`) stands, its
 * failure in plain words by its kind. Refusals (401, 403) are the page's
 * own states and read as failures here too. */
export function terminalsReadState(discovery: AgentDiscoveryState, locale: Locale): ReadState {
  switch (discovery.kind) {
    case "loading":
      return { kind: "reading" };
    case "ready":
      return { kind: "read" };
    case "unauthorized":
    case "forbidden":
      return {
        kind: "failed",
        why: tr(locale, "无权查看这台主机的终端", "Not allowed to list this host's terminals"),
        lastReadAtMs: discovery.lastReadAtMs,
        shown: false,
      };
    case "error":
      return {
        kind: "failed",
        why:
          discovery.cause === "network"
            ? tr(locale, "连不上服务器，读不到这台主机的终端", "Cannot reach the server to list this host's terminals")
            : discovery.cause === "unavailable"
              ? tr(locale, "这台主机的终端服务没有响应", "This host's terminal service is not answering")
              : tr(locale, "读不到这台主机的终端", "Could not list this host's terminals"),
        lastReadAtMs: discovery.lastReadAtMs,
        shown: discovery.previous !== null,
      };
  }
}

/** What the terminal pane says while no terminal is picked: pick one, when
 * this host lists any; else open an agent's details. What the list knows of
 * this host's terminals (none, unknown) it says once, itself. */
export function noTerminalPicked(hasTerminals: boolean, locale: Locale): { title: string; hint: string } {
  if (hasTerminals) {
    return {
      title: tr(locale, "选择一个终端", "Pick a terminal"),
      hint: tr(locale, "从左侧列表选择终端，查看实时屏幕并向它发送指令。", "Pick a terminal on the left to watch its screen and send it messages."),
    };
  }
  return {
    title: tr(locale, "打开左侧智能体的详情", "Open an agent on the left for its details"),
    hint: tr(
      locale,
      "它的屏幕只在运行它的主机上显示；在它的详情里可以给它发消息，它可达时会送到。",
      "Its screen shows only on the host that runs it; its details take a message for it, delivered while it is reachable.",
    ),
  };
}

/** The list of `fleet` (`/api/fleet`'s agents, null until read) and this
 * host's `terminals`, with ended agents when `includeExited`, narrowed by
 * `query` (part of a session or agent id, any case). */
export function agentRoster(
  fleet: FleetRead,
  terminals: readonly DiscoveredTerminal[],
  includeExited: boolean,
  locale: Locale,
  query = "",
): Roster {
  const agentsRead = fleetReadState(fleet, locale);
  if (fleet.agents === null) return { agents: null, agentsRead, exitedHidden: 0, terminals: [...terminals] };
  const needle = query.trim().toLowerCase();
  const matches = (agent: FleetAgent) =>
    needle === "" ||
    agent.session_id.toLowerCase().includes(needle) ||
    agent.agent_id.toLowerCase().includes(needle);
  // Synthetic never-started `agent_term_*` projections are terminal ghosts,
  // never roster agents (the server filters them too; this guards cached
  // and older answers).
  const realAgents = fleet.agents.filter((agent) => !isSyntheticGhostAgent(agent));
  const shown = realAgents.filter((agent) => (includeExited || !exited(agent)) && matches(agent));
  const exitedHidden = includeExited ? 0 : realAgents.filter((agent) => exited(agent) && matches(agent)).length;
  const agents = shown.map((agent) => ({
    agent,
    terminal: matchAgentTerminal(terminals, agent),
  }));
  // Only the terminal a row opens leaves the list below: a session's
  // earlier terminals stay openable there.
  const attached = new Set(agents.flatMap(({ terminal }) => (terminal === null ? [] : [terminal.address])));
  return {
    agents,
    agentsRead,
    exitedHidden,
    terminals: terminals.filter((terminal) => !attached.has(terminal.address)),
  };
}
