// Agents page roster derivation (`/api/fleet` + host terminal discovery).
import type { AgentDiscoveryState, DiscoveredTerminal } from "./agentRuntime.ts";
import type { FleetAgent } from "./fleet.ts";
import { tr, type Locale } from "./i18n.ts";
import type { NodeRow } from "./nodes.ts";

export interface RosterAgent {
  agent: FleetAgent;
  terminal: DiscoveredTerminal | null;
}

export type ReadState =
  | { kind: "reading" }
  | { kind: "read" }
  | { kind: "failed"; why: string; lastReadAtMs: number | null; shown: boolean };

export interface FleetRead {
  agents: readonly FleetAgent[] | null;
  nodes?: readonly NodeRow[] | null;
  error: string | null;
  checkedAt: number | null;
}

export interface Roster {
  agents: RosterAgent[] | null;
  agentsRead: ReadState;
  exitedHidden: number;
  terminals: DiscoveredTerminal[];
}

export const exited = (agent: FleetAgent): boolean => agent.status?.kind === "ended";

export type AgentTerminalTarget =
  | string
  | {
      session_id?: string;
      sessionId?: string;
      agent_id?: string | null;
      agentId?: string | null;
      execution_id?: string | null;
      executionId?: string | null;
      terminal?: string | null;
      remote?: { job_id?: string | null } | null;
    };

function normalizeTarget(target: AgentTerminalTarget) {
  if (typeof target === "string") {
    return { sessionId: target, agentId: null, executionId: null, terminal: null };
  }
  const remoteJobId = target.remote?.job_id ?? null;
  return {
    sessionId: target.session_id ?? target.sessionId ?? "",
    agentId: target.agent_id ?? target.agentId ?? null,
    executionId:
      target.execution_id ?? target.executionId ?? (remoteJobId ? `exec_${remoteJobId}` : null),
    terminal: target.terminal ?? null,
  };
}

export const workspaceMatchesAgent = (
  workspace: string | null | undefined,
  agentId: string,
): boolean =>
  Boolean(workspace && agentId) &&
  (workspace === agentId ||
    workspace!.startsWith(`${agentId}:`) ||
    workspace!.endsWith(`/${agentId}`) ||
    workspace!.includes(`/${agentId}:`));

const pickCandidate = (list: readonly DiscoveredTerminal[]): DiscoveredTerminal | null =>
  list.find((t) => t.state.state === "live") ?? list[0] ?? null;

export function matchAgentTerminal(
  terminals: readonly DiscoveredTerminal[],
  target: AgentTerminalTarget,
): DiscoveredTerminal | null {
  const { sessionId, agentId, executionId, terminal: explicitAddr } = normalizeTarget(target);
  const managed = terminals.filter(
    (t) =>
      t.origin.kind === "spawn_managed" ||
      Boolean(t.labels?.["spawn_job_id"]) ||
      t.labels?.["spawn_role"] === "node_guardian",
  );

  if (explicitAddr) {
    const byAddr = pickCandidate(
      managed.filter(
        (t) =>
          t.address === explicitAddr ||
          (t.origin.kind === "spawn_managed" && t.origin.terminal_name === explicitAddr),
      ),
    );
    if (byAddr) return byAddr;
  }

  const byOwner = pickCandidate(
    managed.filter(
      (t) =>
        (t.origin.kind === "spawn_managed" && t.origin.owner_session === sessionId) ||
        (Boolean(sessionId) && t.labels?.["spawn_session_id"] === sessionId),
    ),
  );
  if (byOwner) return byOwner;

  if (agentId) {
    const byAgentLabel = pickCandidate(
      managed.filter((t) => t.labels?.["spawn_agent_id"] === agentId),
    );
    if (byAgentLabel) return byAgentLabel;
  }

  if (executionId) {
    const bareJobId = executionId.replace(/^exec_/, "");
    const byExec = pickCandidate(
      managed.filter((t) => {
        const termName =
          t.origin.kind === "spawn_managed"
            ? t.origin.terminal_name
            : (t.labels?.["spawn_terminal"] ?? t.name);
        const jobId = t.labels?.["spawn_job_id"];
        return (
          termName === executionId ||
          termName === `spawn-${executionId}` ||
          termName === bareJobId ||
          (Boolean(jobId) && jobId === bareJobId)
        );
      }),
    );
    if (byExec) return byExec;
  }

  if (agentId) {
    const byWs = pickCandidate(
      managed.filter(
        (t) =>
          (t.origin.kind === "spawn_managed" &&
            workspaceMatchesAgent(t.origin.workspace, agentId)) ||
          workspaceMatchesAgent(t.labels?.["spawn_workspace"], agentId),
      ),
    );
    if (byWs) return byWs;
  }
  return null;
}

export const isSyntheticGhostAgent = (agent: FleetAgent): boolean =>
  (agent.agent_id.startsWith("agent_term_") || agent.session_id.startsWith("session_term_")) &&
  agent.status?.kind === "ended" &&
  agent.status.end?.how === "never_started";

export const terminalListRank = (terminal: DiscoveredTerminal): number =>
  (terminal.labels?.["spawn.control"] === "observe_only" ? 2 : 0) +
  (terminal.state.state === "live" ? 0 : 1);

export const compareTerminalListOrder = (a: DiscoveredTerminal, b: DiscoveredTerminal): number =>
  terminalListRank(a) - terminalListRank(b);

export function fleetReadState(fleet: FleetRead, locale: Locale): ReadState {
  if (fleet.error === null) return fleet.agents === null ? { kind: "reading" } : { kind: "read" };
  return {
    kind: "failed",
    why: tr(locale, "读不到服务器上的智能体记录", "Could not read the agents from the server"),
    lastReadAtMs: fleet.agents === null ? null : fleet.checkedAt,
    shown: fleet.agents !== null,
  };
}

export function terminalsReadState(discovery: AgentDiscoveryState, locale: Locale): ReadState {
  if (discovery.kind === "loading") return { kind: "reading" };
  if (discovery.kind === "ready") return { kind: "read" };
  if (discovery.kind === "unauthorized" || discovery.kind === "forbidden") {
    return {
      kind: "failed",
      why: tr(locale, "无权查看这台主机的终端", "Not allowed to list this host's terminals"),
      lastReadAtMs: discovery.lastReadAtMs,
      shown: false,
    };
  }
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

export function agentRoster(
  fleet: FleetRead,
  terminals: readonly DiscoveredTerminal[],
  includeExited: boolean,
  locale: Locale,
  query = "",
): Roster {
  const agentsRead = fleetReadState(fleet, locale);
  if (fleet.agents === null)
    return { agents: null, agentsRead, exitedHidden: 0, terminals: [...terminals] };
  const needle = query.trim().toLowerCase();
  const matches = (a: FleetAgent) =>
    !needle ||
    a.session_id.toLowerCase().includes(needle) ||
    a.agent_id.toLowerCase().includes(needle) ||
    (a.label?.toLowerCase().includes(needle) ?? false) ||
    (a.task_title?.toLowerCase().includes(needle) ?? false) ||
    (a.current_activity?.toLowerCase().includes(needle) ?? false) ||
    (a.node?.toLowerCase().includes(needle) ?? false) ||
    (a.remote?.node?.toLowerCase().includes(needle) ?? false);
  const realAgents = fleet.agents.filter((a) => !isSyntheticGhostAgent(a));
  const shown = realAgents.filter((a) => (includeExited || !exited(a)) && matches(a));
  const exitedHidden = includeExited
    ? 0
    : realAgents.filter((a) => exited(a) && matches(a)).length;
  const agents = shown.map((agent) => ({ agent, terminal: matchAgentTerminal(terminals, agent) }));
  const attached = new Set(agents.flatMap(({ terminal }) => (terminal ? [terminal.address] : [])));
  return {
    agents,
    agentsRead,
    exitedHidden,
    terminals: terminals.filter((t) => !attached.has(t.address)),
  };
}
