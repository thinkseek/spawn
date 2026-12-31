// Fleet, nodes, ordering, hardware, link-health, and host-pressure contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import "./harness/tsxLoader.ts";
import * as O from "../src/ordering.ts";
import * as N from "../src/nodes.ts";
import * as H from "../src/hardware.ts";
import * as HPF from "../src/components/hardware/hardwareProfile.ts";
import * as FD from "../src/fleetDecisions.ts";
import * as LH from "../src/linkHealth.ts";
import * as HP from "../src/hostPressureMute.ts";

test("ordering: task sections, titles, grouping and state words", () => {
  assert.equal(O.taskSection({ state: "running" } as never, { gate: { kind: "open" } } as never), "in_flight");
  assert.equal(O.isOpenTask({ state: "running" } as never, { gate: { kind: "open" } } as never), true);
  assert.ok(O.stateWords("running").length > 0);
  assert.ok(O.TASK_SECTIONS.length >= 1);
  assert.ok(Object.keys(O.SECTION_LABEL).length >= O.TASK_SECTIONS.length);
  assert.ok(O.taskTitle({ brief: "Ship fix" }, "en").includes("Ship fix"));
  const grouped = O.groupTasks(
    [{ id: 1, objective: null, state: "running" } as never],
    (x) => x,
    { gate: { kind: "open" } } as never,
  );
  assert.equal(grouped.reduce((n, g) => n + g.groups.length, 0), 1);
});

test("ordering: missions class/order and active gate", () => {
  assert.equal(O.isActiveMission({ state: "open", halted: false } as never), true);
  assert.equal(O.isActiveMission({ state: null, halted: false } as never), true);
  assert.equal(O.isActiveMission({ state: "done", halted: false } as never), false);
  assert.equal(O.isActiveMission({ state: "done", halted: true } as never), true);
  const a = { id: 1, state: "running", halted: false, gate: {}, tasks: [], created_at_ms: 1, updated_at_ms: 10 };
  const b = { id: 2, state: "planned", halted: false, gate: {}, tasks: [], created_at_ms: 2, updated_at_ms: 2 };
  const ordered = O.orderMissions([b, a] as never);
  assert.equal(ordered.length, 2);
  assert.ok(Number.isFinite(O.compareMissions(a as never, b as never)));
  assert.equal(O.missionClass({ state: "done", halted: false, gate: null, tasks: [] } as never), "closed");
});

test("ordering: agent groups, id split and held tasks", () => {
  assert.deepEqual(O.AGENT_GROUPS, ["always_on", "on_task", "idle", "ended"]);
  assert.deepEqual(O.splitId("agent_worker_x_1"), { head: "agent_worker_x", tail: "_1" });
  const ctx = O.fleetContext(null);
  assert.ok(ctx);
  assert.equal(O.heldTask({ session_id: "s1", agent_id: "a1" }, ctx), null);
});

test("ordering: scope ordering and liveness thresholds", () => {
  assert.ok(O.LIVENESS_THRESHOLDS);
  const emptyScope = {
    scope: "mission",
    mission: 1,
    dimensions: { throughput: { n: 0, landed: 0, previous: 0 } },
  } as never;
  assert.equal(O.isQuietScope(emptyScope), true);
  assert.deepEqual(O.orderScopes([], []), []);
});

test("nodes: normalization, rollout and version badges", () => {
  assert.deepEqual(N.normalizeNodeList(null), []);
  assert.deepEqual(N.normalizeNodes({ nodes: [] }), []);
  assert.throws(() => N.normalizeNodes([]), /not a list of nodes/);
  assert.equal(N.shortBuildSha("abcdef1234567890"), "abcdef12");
  assert.equal(N.shortBuildSha(null), null);
  assert.equal(N.powerText({ power: null }), null);
  assert.equal(N.nodeVersionText({ node_version: "0.1.22" }), "v0.1.22");
  assert.equal(N.nodeVersionText({ node_version: null }), null);
  assert.deepEqual(N.rolloutOf({ state: "current", tag: "v1" }), { state: "current", tag: "v1" });
  assert.equal(N.rolloutOf(null), null);
  assert.equal(N.rolloutText({ state: "behind", tag: "v2" }), "behind");
  assert.equal(N.rolloutText({ state: "upgrading", tag: "v2", build_sha: "abcdef123456" }), "upgrading to v2");
  assert.equal(N.rolloutTone({ state: "current", tag: "v1" }), "ok");
});

test("hardware windows vocabulary and strict validation", () => {
  assert.deepEqual([...H.HARDWARE_WINDOWS], ["1h", "6h", "24h", "7d"]);
  assert.throws(() => H.normalizeHardware({}), /not a valid hardware telemetry payload/);
  const all = { window: "24h", selected_node: null };
  assert.equal(H.hardwareScopeMatches(all, "24h", null), true);
  assert.equal(H.hardwareScopeMatches(all, "24h", "all"), true);
  assert.equal(H.hardwareScopeMatches(all, "6h", null), false);
  assert.equal(H.hardwareScopeMatches(all, "24h", "n1"), false);
  assert.equal(H.hardwareScopeMatches({ window: "24h", selected_node: "n1" }, "24h", " n1 "), true);
  assert.equal(H.hardwareScopeMatches({ window: "1h", selected_node: "n1" }, "24h", "n1"), false);
});

test("hardware topology profiling separates tiers, scales, regions, traffic and offline nodes", () => {
  const mk = (extra: Record<string, unknown>) =>
    H.normalizeHardware({ nodes: [{ name: "n", ...extra }], series: [] }).nodes[0]!;
  const nodes = [
    mk({ name: "n252", kind: "node-v1", state: "live", os: "linux", arch: "x86_64", cores: 192, mem_total_bytes: 2048 * 1024 ** 3, labels: ["tier:tmpfs-bwrap", "oge:games"] }),
    mk({ name: "n199", kind: "node-v1", state: "live", os: "linux", arch: "x86_64", cores: 64, mem_total_bytes: 512 * 1024 ** 3 }),
    mk({ name: "desktop", kind: "node-v1", state: "live", os: "linux", arch: "x86_64", cores: 16, mem_total_bytes: 32 * 1024 ** 3, labels: ["lan", "ipv6"] }),
    mk({ name: "mac24", kind: "node-v1", state: "live", os: "darwin", arch: "aarch64", cores: 10, mem_total_bytes: 24 * 1024 ** 3, power: { on_ac: true, battery_pct: 79, charging: false, remaining_mins: null } }),
    mk({ name: "control-plane", kind: "control-plane", state: "live", os: "linux", arch: "x86_64", cores: 2, mem_total_bytes: 8 * 1024 ** 3, traffic: { month: "2026-12", tx_bytes: 267 * 1024 ** 3, cap_bytes: 200 * 1024 ** 3, cap_kind: "free", tier: "STANDARD" } }),
    mk({ name: "gcp-hk", kind: "relay", state: "live", os: "linux", arch: "x86_64", cores: 2, labels: ["region:asia-east2", "tier:premium"], traffic: { month: "2026-12", tx_bytes: 41 * 1024 ** 3, cap_bytes: 240 * 1024 ** 3, cap_kind: "hard", tier: "PREMIUM", tripped: false } }),
    mk({ name: "vultr", kind: "relay", state: "live", os: "linux", arch: "x86_64", cores: 1, labels: ["region:us-west", "provider:vultr"], traffic: { month: "2026-12", tx_bytes: 180 * 1024 ** 3, tier: "VPS" } }),
    mk({ name: "tx", kind: "relay", state: "live", os: "linux", arch: "x86_64", cores: 2, labels: ["region:cn", "provider:tencent"], traffic: { month: "2026-12", tx_bytes: 5 * 1024 ** 3, tier: "CN" } }),
    mk({ name: "orb", kind: "node-v1", state: "revoked", os: "linux", arch: "aarch64", cores: 9 }),
  ];
  const profiles = HPF.profileNodes(nodes, "zh");
  const byName = new Map(profiles.map((p) => [p.node.name, p]));
  assert.equal(byName.get("n252")?.scaleClass, "XL");
  assert.equal(byName.get("n252")?.weightPct, 100);
  assert.equal(byName.get("n199")?.scaleClass, "L");
  assert.equal(byName.get("mac24")?.formFactor, "laptop");
  assert.equal(byName.get("mac24")?.osArch, "macOS · arm64");
  assert.equal(byName.get("orb")?.inactive, true);
  assert.equal(HPF.isInactiveNode(byName.get("orb")!.node), true);
  const topo = HPF.buildTopology(profiles);
  assert.equal(topo.inactiveCount, 1);
  assert.equal(topo.hubs.length, 5);
  assert.ok(topo.arcs.length >= 4);
  const [bjX, bjY] = HPF.projectGeo(116.4, 39.9);
  const [laX, laY] = HPF.projectGeo(-118.2, 34.0);
  assert.ok(bjX < laX && bjX > 10 && laX < 910 && bjY > 10 && laY > 10);
});

test("fleet decisions and link health tracking", () => {
  assert.ok(FD.windowWords("24h").length > 0);
  const win = FD.decisionsFromApi({});
  assert.equal(win.ladder.counts.rules, 0);
  LH.resetLinkHealthForTests();
  const initial = LH.getLinkHealth();
  assert.equal(initial.inFlight, 0);
  LH.recordReadStart();
  assert.equal(LH.getLinkHealth().inFlight, 1);
  LH.recordReadCancel();
  assert.equal(LH.getLinkHealth().inFlight, 0);
});

test("host pressure parsing, mutes and top offenders", () => {
  assert.equal(HP.pressureOf(null).length, 0);
  const pressures = HP.pressureOf([{ kind: "cpu", value: 90 }]);
  assert.ok(pressures.length >= 1);
  assert.ok(HP.muteChoices(pressures[0]).includes("one_hour"));
  const mute = HP.muteFor("node-a", pressures[0], "one_hour", 10_000)!;
  assert.equal(mute.node, "node-a");
  const nodes = [{ name: "node-a", pressure: pressures }];
  assert.equal(HP.liveMutes([mute], nodes, 15_000).length, 1);
  assert.deepEqual(HP.visiblePressures(nodes, [mute], 15_000), []);
  const mem = new Map<string, string>();
  const store = {
    getItem: (k: string) => mem.get(k) ?? null,
    setItem: (k: string, v: string) => { mem.set(k, v); },
    removeItem: (k: string) => { mem.delete(k); },
  };
  HP.writeMutes(store, [mute]);
  assert.equal(HP.readMutes(store).length, 1);
  assert.deepEqual(HP.topOffenders({ name: "node-a", kind: "worker", os: "linux" }, "memory", []), []);
  assert.equal(HP.HOST_PRESSURE_MUTES_KEY, "spawn.hostPressure.mutes.v1");
});

test("fleet, commands and agent page ignore Object.prototype keys", async () => {
  const [FL, AP, CMD] = await Promise.all([import("../src/fleet.ts"), import("../src/agentPage.ts"), import("../src/commands.ts")]);
  for (const key of ["constructor", "toString", "__proto__", "valueOf"]) {
    assert.equal(FL.allowedStates(key), null); assert.equal(FL.ambiguityQuestion(key), null); assert.equal(typeof FL.reasonText(key), "string"); assert.equal(FL.stateLabelUpper(key as never, "zh"), key);
    assert.equal(CMD.principalWords(key, "zh"), key); assert.equal(CMD.commandSummary("key", key), key); assert.equal(FD.windowWords(key), key);
    assert.equal(AP.judgementLine({ judge: "rules", state: "working", reason: key, rules_state: null, attention: false }, (r) => r, "en"), `Rules: working · ${key}`); assert.equal(AP.judgementLine({ judge: "rules", state: key, reason: null, rules_state: null, attention: false }, (r) => r, "zh"), `规则: ${key.toLowerCase()}`);
  }
});
test("storageBreakdown and storage views project /api/fleet storage truth", async () => {
  const [{ normalizeFleet }, R, { createElement }, { renderToStaticMarkup }, i18n] = await Promise.all([
    import("../src/fleet.ts"), import("../src/resources.ts"), import("react"),
    import("react-dom/server"), import("../src/i18n.ts"),
  ]);
  const GiB = 1024 ** 3, now = Date.now(), locale0 = i18n.getLocale();
  i18n.setLocale("en");
  const fleet = normalizeFleet({ health: { storage: {
    free_bytes: 120 * GiB, days_left: 42, persistent_growth_bytes_per_day: 2 * GiB,
    database: { bytes: 1000, tables: [{ name: "t5", bytes: 60 }, { name: "t1", bytes: 400 }, { name: "t6", bytes: 10 }, { name: "t3", bytes: 100 }, { name: "t2", bytes: 200 }, { name: "t4", bytes: 80 }] },
    workspace_breakdown: { workspace_count: 7, total_bytes: 80 * GiB, repo_bytes: 30 * GiB, git_bytes: 10 * GiB, build_cache_bytes: 40 * GiB,
      workspaces: [{ name: "ws-small", total_bytes: 10 * GiB }, { name: "agent-work-1", total_bytes: 20 * GiB }] },
  }, backups: { dump: { at_ms: now - 3_600_000, key: null, bytes: null }, bundle: { at_ms: now - 7_200_000, key: null, bytes: null } } } });
  const { storage, backups } = fleet.health, s = R.storageBreakdown(storage!, backups);
  assert.deepEqual(s.topTables.map((t) => t.name), ["t1", "t2", "t3", "t4", "t5"]);
  assert.deepEqual([s.topTables[0]?.sharePct, s.daysLeft, s.lastBackupAtMs, s.workspaces?.count], [40, 42, now - 3_600_000, 7]);
  assert.deepEqual(s.workspaces?.top.map((w) => w.name), ["agent-work-1", "ws-small"]);
  const minimal = R.storageBreakdown(R.normalizeStorage({ workspaces: { path: "/ws", bytes: 999 } })!, null);
  assert.deepEqual([minimal.workspaces?.totalBytes, minimal.workspaces?.count, minimal.daysLeft, minimal.lastBackupAtMs], [999, null, null, null]);

  const { StorageBreakdownCard } = await import("../src/components/hardware/HardwareView.tsx");
  const { StoragePulseStrip } = await import("../src/components/home/Home.tsx");
  const card = renderToStaticMarkup(createElement(StorageBreakdownCard, { health: { ...fleet.health, storage: {
    ...storage!, database: { ...storage!.database!, tables: Array.from({ length: 6 }, (_, n) => ({ name: n === 5 ? "pg_table_sixth" : `pg_table_${n + 1}`, bytes: (6 - n) * GiB })) },
    workspace_breakdown: { ...storage!.workspace_breakdown!, workspaces: [{ name: "agent-work-1", total_bytes: 20 * GiB, repo_bytes: 0, git_bytes: 0, build_cache_bytes: 0, files: 0, truncated: false }] },
  } } }));
  assert.ok(card.includes('data-testid="storage-breakdown-card"') && card.includes("PostgreSQL Top 5"));
  assert.ok(card.includes("pg_table_1") && card.includes("pg_table_5") && !card.includes("pg_table_sixth"));
  assert.ok(card.includes("agent-work-1") && card.includes("~42 days") && card.includes("1h ago") && card.includes("2h ago"));
  const nullCard = renderToStaticMarkup(createElement(StorageBreakdownCard, { health: null }));
  assert.ok(nullCard.includes("Storage metrics have not been reported yet."));
  i18n.setLocale("zh");
  assert.ok(renderToStaticMarkup(createElement(StorageBreakdownCard, { health: null })).includes("存储统计尚未上报"));
  i18n.setLocale("en");
  const pulse = renderToStaticMarkup(createElement(StoragePulseStrip, { storage, backups }));
  assert.equal((pulse.match(/data-testid="pulse-storage-/g) ?? []).length, 4);
  assert.ok(pulse.includes("~42d") && pulse.includes("t1") && pulse.includes("7 workspaces") && pulse.includes('href="#/hardware"'));
  assert.equal(renderToStaticMarkup(createElement(StoragePulseStrip, { storage: null })), "");
  i18n.setLocale(locale0);
});

test("HostPressureBanner renders context agents without own polling", async () => {
  const [{ readFileSync }, { createElement }, { renderToStaticMarkup }, B] = await Promise.all([
    import("node:fs"), import("react"), import("react-dom/server"),
    import("../src/components/hardware/HostPressureBanner.tsx"),
  ]);
  const bannerSrc = readFileSync(new URL("../src/components/hardware/HostPressureBanner.tsx", import.meta.url), "utf8");
  const hwSrc = readFileSync(new URL("../src/components/hardware/HardwareView.tsx", import.meta.url), "utf8");
  assert.ok(!bannerSrc.includes("fetchGlobalAgents") && !bannerSrc.includes("useVisiblePoll"));
  assert.ok(hwSrc.includes("value={agentsPoll.data ?? []}"));
  const nodes = [{ name: "node-a", kind: "worker", os: "linux", pressure: [{ kind: "memory", severeSinceMs: null }] }] as never;
  const agents = [{ address: "node-a/alpha", machine: "node-a", name: "alpha-offender",
    state: { state: "live", pid: 4242 }, telemetry: { total_rss_kib: 512 * 1024 } }] as never;
  const html = renderToStaticMarkup(createElement(B.HostPressureAgentsContext.Provider, { value: agents },
    createElement(B.HostPressureBanner, { nodes, now: Date.now(), locale: "en" })));
  assert.ok(html.includes("alpha-offender") && html.includes("RSS 512M"));
  const empty = renderToStaticMarkup(createElement(B.HostPressureBanner, { nodes, now: Date.now(), locale: "en" }));
  assert.ok(!empty.includes("alpha-offender"));
});
