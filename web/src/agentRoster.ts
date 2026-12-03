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

function owner(terminal: DiscoveredTerminal): string | null {
  return terminal.origin.kind === "spawn_managed" ? terminal.origin.owner_session : null;
}

/** Pick an agent's owning terminal from `/api/agents`: live first, else first match. */
export function matchAgentTerminal(
  terminals: readonly DiscoveredTerminal[],
  sessionId: string,
): DiscoveredTerminal | null {
  const own = terminals.filter((terminal) => owner(terminal) === sessionId);
  return own.find((terminal) => terminal.state.state === "live") ?? own[0] ?? null;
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
  const shown = fleet.agents.filter((agent) => (includeExited || !exited(agent)) && matches(agent));
  const exitedHidden = includeExited ? 0 : fleet.agents.filter((agent) => exited(agent) && matches(agent)).length;
  const agents = shown.map((agent) => ({
    agent,
    terminal: matchAgentTerminal(terminals, agent.session_id),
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
