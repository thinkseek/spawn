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

    // Partial telemetry omits empty RSS / gate placeholder columns (zero empty-metric clutter).
    const partial = renderToStaticMarkup(
      React.createElement(SwarmOverview, {
        ...base,
        health: { agent_hours_24h: 12.0, gate_room: [] },
        rawAgents: [
          mkTerm("orb/w1", { machine: "orb", working: true }),
          mkTerm("orb/w2", { machine: "orb", working: false }),
        ],
      }),
    );
    assert.ok(partial.includes('data-testid="swarm-load-bar"'));
    assert.ok(partial.includes("12.0h") && partial.includes("执行 1/2"));
    assert.ok(!partial.includes("暂无遥测"));
    assert.ok(!partial.includes('data-testid="swarm-load-rss"'));
    assert.ok(!partial.includes('data-testid="swarm-load-gate"'));

    // Completely empty telemetry + agents omits the load bar cleanly.
    const emptyBar = renderToStaticMarkup(
      React.createElement(SwarmOverview, { ...base, rawAgents: [] }),
    );
    assert.ok(!emptyBar.includes('data-testid="swarm-load-bar"'));
  } finally {
    setLocale("en");
  }
});

test("large-scale swarm renders uncollapsed adaptive color-cell matrix and non-overlapping show layout", async () => {
  const { adaptiveCellTier, buildSlotBlocks, buildSwarmGroups, deriveDistributionSegments, effectiveSwarmGroupMode, slotSaturationTone } = await import("../src/components/agents/swarmScale.ts");
  const { COLUMNS, SHOW_MAX_VISIBLE_WORKERS, residentPoint, workerPoint } = await import("../src/components/show/layout.ts");
  assert.equal(effectiveSwarmGroupMode("auto", 10, "all", "all"), "flat");
  assert.equal(effectiveSwarmGroupMode("auto", 24, "all", "all"), "node");
  assert.equal(effectiveSwarmGroupMode("auto", 60, "working", "all"), "node");
  assert.deepEqual([adaptiveCellTier(8), adaptiveCellTier(9), adaptiveCellTier(24), adaptiveCellTier(64), adaptiveCellTier(65)], ["rich", "medium", "medium", "small", "micro"]);
  assert.deepEqual(buildSlotBlocks(0, 80, 20), { totalBlocks: 20, filledBlocks: 0 });
  assert.deepEqual(buildSlotBlocks(2, 80, 20), { totalBlocks: 20, filledBlocks: 1 });
  assert.deepEqual(buildSlotBlocks(40, 80, 20), { totalBlocks: 20, filledBlocks: 10 });
  assert.deepEqual([slotSaturationTone(10, 80), slotSaturationTone(64, 80), slotSaturationTone(76, 80)], ["ok", "warn", "bad"]);

  const nodes = Array.from({ length: 10 }, (_, i) => ({
    name: `node-${String(i + 1).padStart(2, "0")}`, state: "live", cores: 32, sampled_ms: Date.now(),
    guardian: { state: i < 2 ? "working" : "idle", live: true, terminal: `node-${String(i + 1).padStart(2, "0")}/g`, activity: "ok", restarts: 0, fallback: false },
  })) as unknown as import("../src/nodes.ts").NodeRow[];
  const mkLarge = (i: number, node: string, agent_status: "working" | "idle" | "blocked"): DiscoveredTerminal => ({
    address: `${node}/w-${i}`, machine: node, name: `worker-${i}`, title: `Worker ${i}`, argv: ["claude"], agent: "claude",
    current_activity: `Step ${i}`, labels: { spawn_agent_id: `agent_worker_${i}` },
    origin: { kind: "spawn_managed", owner_session: `session_worker_${i}` }, state: { state: "live" }, agent_status,
  }) as unknown as DiscoveredTerminal;
  const terminals = [
    ...Array.from({ length: 5 }, (_, i) => mkLarge(i, `node-0${(i % 4) + 1}`, "blocked")),
    ...Array.from({ length: 55 }, (_, i) => mkLarge(10 + i, `node-${String((i % 10) + 1).padStart(2, "0")}`, "working")),
    ...Array.from({ length: 60 }, (_, i) => mkLarge(100 + i, `node-${String((i % 10) + 1).padStart(2, "0")}`, "idle")),
  ];
  try {
    setLocale("zh");
    const html = renderToStaticMarkup(React.createElement(SwarmOverview, {
      locale: "zh", isReadOnly: false, nodes,
      roster: { agents: null, agentsRead: { kind: "ready" }, exitedHidden: 0, terminals },
      rawAgents: terminals, terminalsRead: { kind: "ready" }, statusFilter: "all", onStatusFilterChange() {},
      nodeFilter: "all", onNodeFilterChange() {}, densityMode: "auto", onDensityModeChange() {}, query: "", onQueryChange() {},
      showExternal: false, onShowExternalChange() {}, showExited: false, onShowExitedChange() {},
      summoningNode: null, summonError: null, onDismissSummonError() {}, onSummonGuardian() {}, onSelectTerminal() {}, onOpenAgent() {},
    }));
    assert.ok(html.includes('data-testid="swarm-distribution-bar"'));
    assert.ok(html.includes('data-testid="swarm-node-select"'));
    assert.ok(html.includes('data-guardian-density="compact"'));
    assert.ok(!html.includes('data-testid="guardians-expand-toggle"'));
    assert.equal((html.match(/data-guardian-card=/g) ?? []).length, 10);
    assert.ok(html.includes('data-effective-group="node"'));
    assert.ok(html.includes('data-swarm-density="matrix"'));
    assert.ok(html.includes('data-cell-tier="micro"'));
    assert.ok(!html.includes('data-swarm-group-collapsed="true"'));
    assert.ok(!html.includes('swarm-window-more-'));
    assert.equal((html.match(/data-swarm-tile="matrix"/g) ?? []).length, 120);
    // Matrix legend strictly reflects rendered filteredSwarm (5 attention, 55 working, 60 standby — NOT +10 guardians) and omits zero buckets.
    const legendHtml = html.match(/data-testid="swarm-matrix-legend"[\s\S]*?<\/div>/)?.[0] ?? "";
    assert.ok(legendHtml.includes("需关注") && legendHtml.includes(">5<"));
    assert.ok(legendHtml.includes("执行中") && legendHtml.includes(">55<"));
    assert.ok(legendHtml.includes("待命") && legendHtml.includes(">60<"));
    assert.ok(!legendHtml.includes("异常") && !legendHtml.includes("排队"));
    assert.ok(html.includes('aria-label="查看 node-01 的') && !html.includes('aria-label="查看 node:node-01'));
  } finally {
    setLocale("en");
  }
  const byNode = buildSwarmGroups(
    terminals.slice(0, 20).map((t, i) => ({
      key: t.address, name: t.name, fullId: t.address, role: "worker" as const, roleLabel: "W",
      bucket: i < 5 ? ("attention" as const) : ("working" as const), statusLabel: "", node: t.machine!,
      engineHint: "claude", activity: "", screenPreview: null, sinceMs: null, terminalAddress: t.address,
      sessionId: null, interactive: true, searchHaystack: "",
    })),
    "node", "en",
  );
  assert.ok(byNode[0].attentionCount > 0 && byNode.every((g) => !g.defaultCollapsed));
  assert.equal(deriveDistributionSegments({ all: 10, attention: 2, working: 3, queued: 0, idle: 5, unknown: 0, error: 0 }).length, 3);
  const zone = COLUMNS[1].zone;
  const seen = new Set<string>();
  for (let i = 0; i < 7; i++) { const p = residentPoint(i, 7); assert.ok(p.x > zone.x && p.x < zone.x + zone.width); }
  for (let s = 0; s < SHOW_MAX_VISIBLE_WORKERS; s++) {
    const p = workerPoint(s, 60);
    const k = `${Math.round(p.x)},${Math.round(p.y)}`;
    assert.ok(!seen.has(k)); seen.add(k);
  }
});
