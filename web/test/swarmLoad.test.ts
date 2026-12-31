import assert from "node:assert/strict";
import { test } from "node:test";

import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";

const storage = new Map<string, string>();
const store = {
  getItem: (k: string) => storage.get(k) ?? null,
  setItem: (k: string, v: string) => void storage.set(k, String(v)),
  removeItem: (k: string) => void storage.delete(k),
  clear: () => void storage.clear(),
  key: (i: number) => [...storage.keys()][i] ?? null,
  get length() {
    return storage.size;
  },
};
Object.defineProperty(globalThis, "localStorage", { value: store, configurable: true });
Object.defineProperty(globalThis, "window", {
  value: { localStorage: store, addEventListener() {}, removeEventListener() {}, matchMedia: () => ({ matches: false }) },
  configurable: true,
});

import type { DiscoveredTerminal } from "../src/agentRuntime.ts";
import type { FleetHealth } from "../src/fleet.ts";
import { setLocale } from "../src/i18n.ts";
const React = await import("react");
const { renderToStaticMarkup } = await import("react-dom/server");
const { deriveSwarmLoadSummary, formatRssKib } = await import("../src/components/agents/swarmLoad.ts");
const { SwarmOverview } = await import("../src/components/agents/SwarmOverview.tsx");

type HealthSlice = Pick<FleetHealth, "agent_hours_24h" | "gate_room">;

const mkTerm = (
  address: string,
  opts: { machine?: string; live?: boolean; working?: boolean; rssKib?: number } = {},
): DiscoveredTerminal =>
  ({
    address,
    machine: opts.machine,
    labels: {},
    state: { state: opts.live === false ? "exited" : "live" },
    agent_status: opts.working === false ? "idle" : "working",
    ...(opts.rssKib !== undefined
      ? { telemetry: { process_count: 2, child_count: 1, total_rss_kib: opts.rssKib } }
      : {}),
  }) as unknown as DiscoveredTerminal;

test("deriveSwarmLoadSummary combines agent_hours_24h, gate_room, and live RSS per node", () => {
  const health: HealthSlice = {
    agent_hours_24h: 48,
    gate_room: [
      { mission: 1, name: "m1", task: 101, since_ms: 1, last_ms: 2, waits: 4, escalated: true },
      { mission: 2, name: "m2", task: null, since_ms: null, last_ms: null, waits: 2, escalated: false },
    ],
  };
  const terminals = [
    mkTerm("orb/p1", { machine: "orb", rssKib: 512 * 1024, working: true }),
    mkTerm("orb/p2", { machine: "orb", rssKib: 512 * 1024, working: false }),
    mkTerm("mac24/p3", { rssKib: 2 * 1024 * 1024 }),
    mkTerm("mac24/exited", { live: false, rssKib: 8 * 1024 * 1024 }),
    mkTerm("n3/p4", { machine: "n3", rssKib: 0 }),
    mkTerm("n3/no-telemetry", {}),
  ];
  const s = deriveSwarmLoadSummary(health, terminals);
  assert.equal(s.agent_hours_24h, 48);
  assert.equal(s.avg_concurrency_24h, 2);
  assert.equal(s.live_agents, 5);
  assert.equal(s.working_agents, 4);
  assert.equal(s.gate_rooms, 2);
  assert.equal(s.gate_active_tasks, 1, "only rooms with a non-null task hold a task");
  assert.equal(s.gate_waits, 6);
  assert.equal(s.gate_escalated, 1);

  assert.equal(s.rss_total_kib, 3 * 1024 * 1024);
  assert.equal(s.rss_terminals, 3);
  assert.deepEqual(
    s.rss_nodes.map((n) => [n.node, n.rss_kib, n.processes]),
    [
      ["mac24", 2 * 1024 * 1024, 1],
      ["orb", 1024 * 1024, 2],
    ],
  );
  assert.ok(Math.abs(s.rss_nodes[0].share - 2 / 3) < 1e-9);

  const empty = deriveSwarmLoadSummary(null, []);
  assert.equal(empty.agent_hours_24h, null);
  assert.equal(empty.avg_concurrency_24h, null);
  assert.equal(empty.gate_rooms, 0);
  assert.equal(empty.rss_total_kib, 0);
  assert.deepEqual(empty.rss_nodes, []);

  assert.equal(formatRssKib(512 * 1024), "512 MiB");
  assert.equal(formatRssKib(2 * 1024 * 1024), "2.0 GiB");
  assert.equal(formatRssKib(12 * 1024 * 1024), "12.00 GiB");
});

test("SwarmOverview renders the compact utilization + gate queue + RSS density bar", () => {
  const health: HealthSlice = {
    agent_hours_24h: 36.5,
    gate_room: [
      { mission: 3, name: "m3", task: 12, since_ms: 1, last_ms: null, waits: 5, escalated: true },
    ],
  };
  const rawAgents = [
    mkTerm("orb/w1", { machine: "orb", rssKib: 1024 * 1024, working: true }),
    mkTerm("orb/w2", { machine: "orb", rssKib: 1024 * 1024, working: false }),
  ];
  const base = {
    locale: "zh" as const,
    isReadOnly: true,
    nodes: null,
    roster: { agents: null, agentsRead: { kind: "ready" as const }, exitedHidden: 0, terminals: [] },
    rawAgents,
    terminalsRead: { kind: "ready" as const },
    statusFilter: "all" as const,
    onStatusFilterChange() {},
    nodeFilter: "all",
    onNodeFilterChange() {},
    densityMode: "auto" as const,
    onDensityModeChange() {},
    query: "",
    onQueryChange() {},
    showExternal: false,
    onShowExternalChange() {},
    showExited: false,
    onShowExitedChange() {},
    summoningNode: null,
    summonError: null,
    onDismissSummonError() {},
    onSummonGuardian() {},
    onSelectTerminal() {},
    onOpenAgent() {},
  };

  try {
    setLocale("zh");
    const html = renderToStaticMarkup(React.createElement(SwarmOverview, { ...base, health }));
    assert.ok(html.includes('data-testid="swarm-load-bar"'));
    assert.ok(html.includes("代理利用率") && html.includes("36.5h"));
    assert.ok(html.includes("均载 1.5") && html.includes("执行 1/2"));
    assert.ok(html.includes("门禁队列") && html.includes("累计等待 5 次") && html.includes("1 升级"));
    assert.ok(html.includes("节点 RSS 密度") && html.includes(formatRssKib(2 * 1024 * 1024)));
    assert.ok(html.includes("orb 100%"));

    // Backwards-compatible without health prop.
    const withoutHealth = renderToStaticMarkup(React.createElement(SwarmOverview, { ...base, rawAgents: [] }));
    assert.ok(withoutHealth.includes('data-testid="swarm-load-bar"'));
    assert.ok(withoutHealth.includes("暂无遥测"));
  } finally {
    setLocale("en");
  }
});
