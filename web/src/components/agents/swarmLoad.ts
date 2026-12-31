import type { DiscoveredTerminal } from "../../agentRuntime.ts";
import type { FleetHealth } from "../../fleet.ts";
import { terminalMachine } from "../../terminalGeometry.ts";

export interface SwarmNodeRss {
  node: string;
  rss_kib: number;
  processes: number;
  share: number;
}

export interface SwarmLoadSummary {
  agent_hours_24h: number | null;
  avg_concurrency_24h: number | null;
  working_agents: number;
  live_agents: number;
  gate_rooms: number;
  gate_active_tasks: number;
  gate_waits: number;
  gate_escalated: number;
  rss_total_kib: number;
  rss_terminals: number;
  rss_nodes: SwarmNodeRss[];
}

const nodeOf = (t: DiscoveredTerminal): string =>
  t.machine?.trim() || terminalMachine(t.address) || "orb";

export function deriveSwarmLoadSummary(
  health: Pick<FleetHealth, "agent_hours_24h" | "gate_room"> | null | undefined,
  terminals: readonly DiscoveredTerminal[],
): SwarmLoadSummary {
  const agentHours = health?.agent_hours_24h ?? null;
  const rooms = health?.gate_room ?? [];
  const rssByNode = new Map<string, { rss_kib: number; processes: number }>();
  let rssTotal = 0;
  let rssTerminals = 0;
  let workingAgents = 0;
  let liveAgents = 0;

  for (const t of terminals) {
    if (t.state.state !== "live") continue;
    liveAgents += 1;
    if (t.agent_status === "working") workingAgents += 1;
    const rss = t.telemetry?.total_rss_kib;
    if (rss === undefined || !Number.isFinite(rss) || rss <= 0) continue;
    const node = nodeOf(t);
    const prev = rssByNode.get(node) ?? { rss_kib: 0, processes: 0 };
    prev.rss_kib += rss;
    prev.processes += 1;
    rssByNode.set(node, prev);
    rssTotal += rss;
    rssTerminals += 1;
  }

  const rss_nodes = [...rssByNode.entries()]
    .map(([node, v]) => ({
      node,
      rss_kib: v.rss_kib,
      processes: v.processes,
      share: rssTotal > 0 ? v.rss_kib / rssTotal : 0,
    }))
    .sort((a, b) => b.rss_kib - a.rss_kib || a.node.localeCompare(b.node));

  return {
    agent_hours_24h: agentHours,
    avg_concurrency_24h: agentHours !== null ? agentHours / 24 : null,
    working_agents: workingAgents,
    live_agents: liveAgents,
    gate_rooms: rooms.length,
    gate_active_tasks: rooms.filter((r) => r.task !== null && r.task !== undefined).length,
    gate_waits: rooms.reduce((sum, r) => sum + r.waits, 0),
    gate_escalated: rooms.filter((r) => r.escalated).length,
    rss_total_kib: rssTotal,
    rss_terminals: rssTerminals,
    rss_nodes,
  };
}

export function formatRssKib(kib: number): string {
  if (!Number.isFinite(kib) || kib <= 0) return "0 MiB";
  const mib = kib / 1024;
  if (mib < 1024) return `${mib < 10 ? mib.toFixed(1) : Math.round(mib)} MiB`;
  return `${(mib / 1024).toFixed(mib / 1024 < 10 ? 1 : 2)} GiB`;
}
