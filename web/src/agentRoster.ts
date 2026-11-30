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

import type { DiscoveredTerminal } from "./agentRuntime.ts";
import type { FleetAgent } from "./fleet.ts";

/** One agent of the list. */
export interface RosterAgent {
  agent: FleetAgent;
  /** This host's terminal of it (its `spawn_owner` label names the
   * session): the live one, else the first; null on a host that runs none
   * of it. */
  terminal: DiscoveredTerminal | null;
}

export interface Roster {
  /** The agents shown, in the board's order (the supervisor first): all
   * but the ended ones, unless exited ones are asked for; null until the
   * fleet is read. */
  agents: RosterAgent[] | null;
  /** How many ended agents are left out. */
  exitedHidden: number;
  /** This host's terminals no agent shown owns: external ones, and
   * Spawn's of a session not shown. */
  terminals: DiscoveredTerminal[];
}

/** Whether an agent's engine is gone for good: its status is `ended`. */
export function exited(agent: FleetAgent): boolean {
  return agent.status?.kind === "ended";
}

function owner(terminal: DiscoveredTerminal): string | null {
  return terminal.origin.kind === "spawn_managed" ? terminal.origin.owner_session : null;
}

/** The list of `fleet` (`/api/fleet`'s agents, null until read) and this
 * host's `terminals`, with ended agents when `includeExited`, narrowed by
 * `query` (part of a session or agent id, any case). */
export function agentRoster(
  fleet: readonly FleetAgent[] | null,
  terminals: readonly DiscoveredTerminal[],
  includeExited: boolean,
  query = "",
): Roster {
  if (fleet === null) return { agents: null, exitedHidden: 0, terminals: [...terminals] };
  const needle = query.trim().toLowerCase();
  const matches = (agent: FleetAgent) =>
    needle === "" ||
    agent.session_id.toLowerCase().includes(needle) ||
    agent.agent_id.toLowerCase().includes(needle);
  const shown = fleet.filter((agent) => (includeExited || !exited(agent)) && matches(agent));
  const exitedHidden = includeExited ? 0 : fleet.filter((agent) => exited(agent) && matches(agent)).length;
  const sessions = new Set(shown.map((agent) => agent.session_id));
  return {
    agents: shown.map((agent) => {
      const own = terminals.filter((terminal) => owner(terminal) === agent.session_id);
      return { agent, terminal: own.find((terminal) => terminal.state.state === "live") ?? own[0] ?? null };
    }),
    exitedHidden,
    terminals: terminals.filter((terminal) => {
      const session = owner(terminal);
      return session === null || !sessions.has(session);
    }),
  };
}
