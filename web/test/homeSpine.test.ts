// Focused contracts for Home unified alerts, non-empty StoragePulseStrip,
// 总 → 分 → 总 FleetView spine, and unified Inbox ops handling center.
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import "./harness/tsxLoader.ts";

process.env.NODE_ENV = "production";
const noop = (): void => {};
const store = new Map<string, string>();
const storageShim = {
  getItem: (k: string) => store.get(k) ?? null,
  setItem: (k: string, v: string) => void store.set(k, String(v)),
  removeItem: (k: string) => void store.delete(k),
  clear: () => store.clear(),
  key: (i: number) => [...store.keys()][i] ?? null,
  get length() { return store.size; },
};
const win = {
  localStorage: storageShim, sessionStorage: storageShim,
  matchMedia: () => ({ matches: false, addListener: noop, removeListener: noop, addEventListener: noop, removeEventListener: noop }),
  addEventListener: noop, removeEventListener: noop, dispatchEvent: () => false,
  location: { href: "http://home.test/#/fleet", origin: "http://home.test", protocol: "http:", host: "home.test", hostname: "home.test", port: "", pathname: "/", search: "", hash: "#/fleet" },
  history: { replaceState: noop, pushState: noop },
  requestAnimationFrame: (cb: (t: number) => void) => setTimeout(() => cb(0), 0), cancelAnimationFrame: noop,
  setTimeout, clearTimeout, setInterval, clearInterval, innerWidth: 1440, innerHeight: 900,
};
for (const [k, v] of [["window", win], ["localStorage", storageShim], ["sessionStorage", storageShim], ["matchMedia", win.matchMedia]] as const) {
  Object.defineProperty(globalThis, k, { value: v, configurable: true, writable: true });
}

const { createElement } = await import("react");
const { renderToStaticMarkup } = await import("react-dom/server");
const i18n = await import("../src/i18n.ts");
const { groupOpsAlerts, normalizeHome } = await import("../src/homeModel.ts");
const { normalizeStorage, normalizeBackups } = await import("../src/resources.ts");
const { SystemStatusHero, StoragePulseStrip, ClusterNodesStrip, AgentsNowCard, MissionCompletionCard, taskCellTone } = await import("../src/components/home/Home.tsx");
const { FleetView } = await import("../src/components/fleet/FleetView.tsx");
const { InboxView, collapseRecentToolRows } = await import("../src/components/inbox/InboxView.tsx");
const { Sidebar } = await import("../src/components/Sidebar.tsx");

const GiB = 1024 ** 3;
const baseHomeJson = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
const renderAt = (locale: "zh" | "en", comp: unknown, props: Record<string, unknown>) => {
  i18n.setLocale(locale);
  return renderToStaticMarkup(createElement(comp as never, props as never));
};
const testIdsInOrder = (html: string, ids: readonly string[]) => {
  let prev = -1;
  for (const id of ids) {
    const idx = html.indexOf(`data-testid="${id}"`);
    assert.ok(idx > prev, `expected data-testid="${id}" after offset ${prev}`);
    prev = idx;
  }
};

const DUP_REASONS = [
  { kind: "ops_alert", alerts: [{ key: "a1", kind: "drill_failed", subject: "missions" }, { key: "a2", kind: "drill_failed", subject: "missions" }, { key: "a3", kind: "drill_failed", subject: "missions" }, { key: "b1", kind: "drill_failed", subject: "oge-games" }] },
  { kind: "outage_alert", alerts: [{ key: "c1", kind: "archive_failed", subject: "n199" }, { key: "c2", kind: "archive_failed", subject: "n199" }] },
];
const HEALING = [
  { key: "h1", kind: "server_error", subject: "spawn-serve", text: "500", handler: "ops_resident", fired_at_ms: 1 },
  { key: "h2", kind: "server_error", subject: "spawn-serve", text: "500", handler: "ops_resident", fired_at_ms: 2 },
];

test("SystemStatusHero dedupes ops_alert/outage_alert into one unified bar linking to #/inbox", () => {
  const groups = groupOpsAlerts(DUP_REASONS as never);
  assert.deepEqual(groups.map((g) => [g.kind, g.subject, g.count]), [["drill_failed", "missions", 3], ["drill_failed", "oge-games", 1], ["archive_failed", "n199", 2]]);
  assert.equal(groups[0]?.href, "#/hardware");
  assert.equal(groups[2]?.href, "#/hardware");

  const home = normalizeHome(baseHomeJson);
  const heroProps = {
    status: { ...home.system_status, tone: "attention", reasons: [...DUP_REASONS, { kind: "mission_halted", missions: [{ id: 18, name: "deploy" }] }], ops_handling: HEALING } as never,
    cluster: home.cluster, alwaysOn: home.always_on, agents: home.agents, missions: home.missions, onShowMissions: noop, onShowAgents: noop,
  };
  const html = renderAt("zh", SystemStatusHero, heroProps);
  testIdsInOrder(html, ["system-reasons", "system-ops-alerts", "home-ops-inbox-link"]);
  assert.ok(html.includes("3 类运维告警") && html.includes("等 3 类") && html.includes("恢复演练失败") && html.includes("另有 2 项运维自愈中") && html.includes("任务阻断"));
  assert.ok(html.includes('data-testid="ops-handling-toggle"') && html.includes('aria-expanded="false"') && html.includes("lucide-chevron-down"));
  assert.equal((html.match(/data-testid="home-ops-inbox-link"/g) ?? []).length, 1);
  assert.ok(!html.includes("恢复演练失败 · missions</span>") && !html.includes("运维告警 · 恢复演练失败"));
  assert.ok(html.includes('href="#/missions?mission=18"'));

  const en = renderAt("en", SystemStatusHero, heroProps);
  assert.ok(en.includes("3 ops alerts") && en.includes("View &amp; handle in Inbox"));

  const withBanner = renderAt("zh", SystemStatusHero, { ...heroProps, bannerShown: true });
  const linkTag = /<a[^>]*data-testid="home-ops-inbox-link"[^>]*>/.exec(withBanner)?.[0] ?? "";
  assert.ok(linkTag.length > 0 && !linkTag.includes("bg-accent "), "ops link demotes to secondary when attention banner owns primary CTA");
});

test("StoragePulseStrip renders compact populated metrics only and never — placeholder cards", () => {
  i18n.setLocale("zh");
  const renderStrip = (storage: unknown, backups?: unknown) => renderToStaticMarkup(createElement(StoragePulseStrip, { storage: storage as never, backups: backups as never }));

  assert.equal(renderStrip(null, { dump: { at_ms: Date.now() } }), "");
  assert.equal(renderStrip(normalizeStorage({ free_bytes: null, days_left: null, database: { bytes: null, tables: [] }, workspaces: null, workspace_breakdown: null }), { dump: null, bundle: null }), "");

  const html = renderStrip(normalizeStorage({ database: { bytes: 4 * GiB, tables: [{ name: "tasks", bytes: GiB }] } }), normalizeBackups({ dump: { at_ms: Date.now() - 3_600_000 }, bundle: null }));
  assert.ok(html.includes('data-testid="home-storage-pulse"'));
  assert.equal((html.match(/data-testid="pulse-storage-/g) ?? []).length, 2);
  assert.ok(html.includes('data-testid="pulse-storage-pg"') && html.includes('data-testid="pulse-storage-backups"') && !html.includes("pulse-storage-runway") && !html.includes("pulse-storage-workspaces") && !html.includes("—"));
  assert.ok(html.includes("硬件与存储") && html.includes('href="#/hardware"'));

  const freeOnly = renderStrip(normalizeStorage({ free_bytes: 80 * GiB }), null);
  assert.ok(freeOnly.includes('data-testid="pulse-storage-runway"') && !freeOnly.includes("pulse-storage-pg") && !freeOnly.includes("—"));
});

const renderFleet = (data: ReturnType<typeof normalizeHome>) => renderAt("zh", FleetView, {
  home: { data, error: null, checkedAt: Date.now() },
  fleet: { data: { agents: [], health: { storage: normalizeStorage({ database: { bytes: GiB } }), backups: null } }, error: null },
  context: { known: false, residents: null, approved: [], openTasks: new Map(), lastTasks: new Map() },
  readOnly: false, onShowMissions: noop, onOpenInbox: noop, onShowAgents: noop, selectedId: null, onSelect: noop, onOpenTimeline: noop,
});

test("FleetView follows 总 → 分 → 总 spine with infra grouped after workGrid", () => {
  const home = normalizeHome(baseHomeJson);
  const wellHome = { ...home, cluster: { ...home.cluster, nodes: home.cluster.nodes.map((n) => ({ ...n, state: "live" as const })) }, action_required: { ...home.action_required, act_count: 2 } };
  const html = renderFleet(wellHome);
  testIdsInOrder(html, ["home-attention-banner", "home-system-hero", "home-work-grid", "home-infra-layer", "home-storage-pulse", "home-quick-request"]);
  assert.ok(html.indexOf("节点实时矩阵") > html.indexOf('data-testid="home-infra-layer"'));

  assert.ok(!renderFleet({ ...wellHome, action_required: { ...wellHome.action_required, act_count: 0, items: [] } }).includes('data-testid="home-attention-banner"'));

  const degraded = renderFleet(home);
  assert.ok(degraded.indexOf("节点实时矩阵") < degraded.indexOf('data-testid="home-work-grid"'));
  testIdsInOrder(degraded, ["home-system-hero", "home-work-grid", "home-storage-pulse", "home-quick-request"]);
});

test("InboxView surfaces deduped ops alerts and self-healing items in one unified section", () => {
  const home = normalizeHome({ ...baseHomeJson, system_status: { ...baseHomeJson.system_status, reasons: DUP_REASONS, ops_handling: HEALING } });
  const zh = renderAt("zh", InboxView, { items: [], actCount: 0, error: null, home, readOnly: false, onOpenAgent: noop });
  assert.ok(zh.includes('data-testid="inbox-ops-section"') && zh.includes("运维告警与自愈（统一处置）") && zh.includes("无需逐个手修") && zh.includes("×3") && zh.includes("×2"));
  assert.equal((zh.match(/data-ops-key=/g) ?? []).length, 3);
  assert.ok(zh.includes("交主控排查") && zh.includes("查看详情") && zh.includes('href="#/hardware"') && zh.includes('data-testid="inbox-ops-healing"') && zh.includes("运维常驻自愈") && zh.includes('href="#/fleet/session_supervisor"'));
  assert.ok(zh.includes("暂无人工拍板事项 · 3 类运维告警待处置") && !zh.includes("所有待处理事项已清空"));
  assert.ok(zh.includes('href="#/fleet/session_supervisor" class="sp-touch-hit inline-flex h-6 items-center rounded-control text-micro font-medium text-info hover:underline pointer-coarse:h-7'));

  const ro = renderAt("zh", InboxView, { items: [], actCount: 0, error: null, home, readOnly: true, onOpenAgent: noop });
  assert.ok(ro.includes('data-testid="inbox-ops-section"') && !ro.includes("交主控排查</button>"));
  const clean = renderAt("zh", InboxView, { items: [], actCount: 0, error: null, home: { ...home, system_status: { ...home.system_status, reasons: [], ops_handling: [] } }, onOpenAgent: noop });
  assert.ok(!clean.includes('data-testid="inbox-ops-section"') && clean.includes("所有待处理事项已清空"));
  i18n.setLocale("en");
});

test("Sidebar demotes Message Master button weight while Inbox attention count or ops banner CTA is active", () => {
  const base = { view: "fleet" as const, transport: { kind: "live" as const, rttMs: 12 }, onNavigate: noop, onOpenMaster: noop };
  const activeHtml = renderAt("zh", Sidebar, { ...base, attention: { count: 1, error: null } });
  const opsDemotedHtml = renderAt("zh", Sidebar, { ...base, attention: { count: 0, error: null }, demoteMasterPrimary: true });
  const calmHtml = renderAt("zh", Sidebar, { ...base, attention: { count: 0, error: null } });
  assert.ok(activeHtml.includes("bg-surface") && activeHtml.includes("text-primary") && !activeHtml.includes("text-primary-foreground"));
  assert.ok(opsDemotedHtml.includes("bg-surface") && opsDemotedHtml.includes("text-primary") && !opsDemotedHtml.includes("text-primary-foreground"));
  assert.ok(calmHtml.includes("bg-primary ") && calmHtml.includes("text-primary-foreground"));
  const autoHtml = renderAt("zh", Sidebar, { ...base, view: "automation" as const, attention: { count: 0, error: null } });
  const navHtml = autoHtml.match(/<nav[\s\S]*?<\/nav>/)?.[0] ?? "";
  assert.equal((navHtml.match(/bg-surface-selected/g) ?? []).length, 1);
  assert.equal((navHtml.match(/aria-current="page"/g) ?? []).length, 1);
  assert.ok(navHtml.includes("sp-touch-hit"));
});

test("taskCellTone prioritizes conflicts/handlers/errors, ClusterNodesStrip balances 3-node grids, and AgentsNowCard omits zero legend buckets", () => {
  const mkTask = (state_label: string, extra: Record<string, unknown> = {}) =>
    ({ task_id: 1, title: "t", state_label, since_ms: null, conflicts: 0, earlier_conflicts: 0, handler: null, ...extra }) as never;
  assert.equal(taskCellTone(mkTask("aborted at budget")), "error");
  assert.equal(taskCellTone(mkTask("gating", { conflicts: 2 })), "attention");
  assert.equal(taskCellTone(mkTask("in review", { handler: { kind: "auto_retry", next_retry_at_ms: 1 } })), "attention");
  assert.equal(taskCellTone(mkTask("stuck")), "attention");
  assert.equal(taskCellTone(mkTask("waiting for its worker")), "queued");
  assert.equal(taskCellTone(mkTask("gating")), "queued");
  assert.equal(taskCellTone(mkTask("landing")), "queued");
  assert.equal(taskCellTone(mkTask("in work")), "working");
  assert.equal(taskCellTone(mkTask("in_progress")), "working");
  assert.equal(taskCellTone(mkTask("delivered")), "working");
  assert.equal(taskCellTone(mkTask("in review")), "working");
  assert.equal(taskCellTone(mkTask("idle")), "idle");

  const home = normalizeHome(baseHomeJson);
  const threeNodes = Array.from({ length: 3 }, (_, i) => ({
    name: `n${i}`, kind: "worker" as const, state: "live" as const, last_seen_ms: Date.now(), always_on: true,
  }));
  const stripHtml = renderAt("zh", ClusterNodesStrip, {
    cluster: { ...home.cluster, nodes: threeNodes }, onShowHardware: noop,
  });
  assert.ok(stripHtml.includes("lg:grid-cols-3") && !stripHtml.includes("lg:grid-cols-4"));

  const tenRunning = Array.from({ length: 10 }, (_, i) => ({
    session_id: `s${i}`, agent_id: `a${i}`, role: { kind: "worker" as const }, bucket: "running" as const,
    since_ms: null, task: null, doing: { kind: "status" as const }, label: `W${i}`, remote: { node: "n252", state: "leased" },
  }));
  const matrixHtml = renderAt("zh", AgentsNowCard, {
    model: { running: 10, queued: 0, waiting_human: 0, unreachable: 0, idle: 0, total: 10, items: tenRunning },
    onOpenAgent: noop,
  });
  assert.ok(matrixHtml.includes("运行") && !matrixHtml.includes(">排队<") && !matrixHtml.includes(">异常<") && !matrixHtml.includes(">空闲<"));

  const untitledHtml = renderAt("zh", MissionCompletionCard, {
    model: {
      ...home.missions,
      items: [{
        id: 4, name: "Spawn self-iteration", status: { kind: "active" as const },
        total_tasks: 1, completed_tasks: 0, in_flight_tasks: 1, completion_pct: 0, landed_today: 0,
        in_flight: [{ task_id: 812, title: null, state_label: "in_progress", since_ms: Date.now() - 60_000, conflicts: 0, earlier_conflicts: 0, handler: null }],
      }],
    },
    agents: {
      running: 1, queued: 0, waiting_human: 0, unreachable: 0, idle: 0, total: 1,
      items: [{
        session_id: "s812", agent_id: "a812", role: { kind: "worker" as const }, bucket: "running" as const,
        since_ms: Date.now() - 60_000, doing: { kind: "status" as const },
        label: "Worker on n252 · task #812 · Hardware sampler keeps memory exact",
        task: { mission_id: 4, mission_name: "Spawn self-iteration", task_id: 812, title: null, state_label: "in_progress" },
      }],
    },
    onShowMissions: noop,
  });
  assert.ok(untitledHtml.includes("Hardware sampler keeps memory exact"));
  assert.ok(!untitledHtml.includes("未命名任务"));

  const collapsed = collapseRecentToolRows([
    { span: { id: "1", kind: "tool", label: "Bash", summary: "Bash", failed: false, state: "open", start: 3000 } },
    { span: { id: "2", kind: "tool", label: "Bash", summary: null, failed: false, state: "open", start: 2000 } },
    { span: { id: "3", kind: "tool", label: "Bash", summary: "cargo test", failed: false, state: "done", start: 1000 } },
  ]);
  assert.equal(collapsed.length, 2);
  assert.equal(collapsed[0]?.count, 2);
  assert.equal(collapsed[0]?.detail, null);
  assert.equal(collapsed[1]?.detail, "cargo test");
  i18n.setLocale("en");
});
