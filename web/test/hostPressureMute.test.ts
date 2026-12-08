import assert from "node:assert/strict";
import { test } from "node:test";

import type { DiscoveredTerminal } from "../src/agent-runtime/types.ts";
import { normalizeHardware } from "../src/hardware.ts";
import {
  HOST_PRESSURE_MUTES_KEY,
  liveMutes,
  muteChoices,
  muteFor,
  pressureOf,
  readMutes,
  tomorrowMorningMs,
  topOffenders,
  visiblePressures,
  writeMutes,
  type HostPressure,
  type HostPressureMute,
} from "../src/hostPressureMute.ts";

const NOW = Date.UTC(2026, 11, 8, 12, 0, 0);
const mem = (severeSinceMs: number | null): HostPressure => ({ kind: "memory", severeSinceMs });
const node = (name: string, pressure: HostPressure[]) => ({ name, pressure });

function memoryStore() {
  const map = new Map<string, string>();
  return {
    getItem: (k: string) => map.get(k) ?? null,
    setItem: (k: string, v: string) => void map.set(k, v),
    map,
  };
}

test("pressureOf reads the wire list; an older server's missing field is no pressure", () => {
  assert.deepEqual(pressureOf(undefined), []);
  assert.deepEqual(pressureOf({ memory: 1 }), []);
  assert.deepEqual(
    pressureOf([
      { kind: "memory", severe_since_ms: 1_000 },
      { kind: "cpu", severe_since_ms: null },
      { kind: "io", severe_since_ms: 5 },
      { kind: "memory", severe_since_ms: 2_000 },
      { kind: "disk", severe_since_ms: -3 },
      "junk",
    ]),
    [mem(1_000), { kind: "cpu", severeSinceMs: null }, { kind: "disk", severeSinceMs: null }],
  );
  const hw = normalizeHardware({
    nodes: [
      { name: "n1", pressure: [{ kind: "memory", severe_since_ms: 7 }] },
      { name: "old" },
    ],
    series: [],
  });
  assert.deepEqual(hw.nodes.map((n) => n.pressure), [[mem(7)], []]);
});

test("until_clear is offered only with a known episode start", () => {
  assert.deepEqual(muteChoices(mem(1_000)), ["until_clear", "one_hour", "until_tomorrow_morning"]);
  assert.deepEqual(muteChoices(mem(null)), ["one_hour", "until_tomorrow_morning"]);
  assert.equal(muteFor("n1", mem(null), "until_clear", NOW), null);
});

test("until_clear hides the same episode and shows a relapse at once", () => {
  const mute = muteFor("n1", mem(1_000), "until_clear", NOW)!;
  assert.deepEqual(mute, { node: "n1", kind: "memory", policy: { kind: "until_clear", severeSinceMs: 1_000 } });
  const far = NOW + 30 * 86_400_000;
  assert.deepEqual(visiblePressures([node("n1", [mem(1_000)])], [mute], far), [], "same episode stays hidden");
  // The episode clears (no pressure), then relapses with a new start.
  assert.deepEqual(liveMutes([mute], [node("n1", [])], NOW), [], "a cleared episode drops its mute");
  assert.deepEqual(visiblePressures([node("n1", [mem(9_000)])], [mute], NOW), [{ node: "n1", pressure: mem(9_000) }]);
});

test("timed mutes hide until they end; a kind or node not rendered then is never covered", () => {
  const hour = muteFor("n1", mem(null), "one_hour", NOW)!;
  assert.deepEqual(hour.policy, { kind: "timed", untilMs: NOW + 3_600_000 });
  const nodes = [node("n1", [mem(null), { kind: "cpu", severeSinceMs: 5 }]), node("n2", [mem(null)])];
  assert.deepEqual(
    visiblePressures(nodes, [hour], NOW + 3_599_999),
    [
      { node: "n1", pressure: { kind: "cpu", severeSinceMs: 5 } },
      { node: "n2", pressure: mem(null) },
    ],
  );
  assert.equal(visiblePressures(nodes, [hour], NOW + 3_600_000).length, 3, "expired mute shows again");
  assert.deepEqual(liveMutes([hour], [], NOW + 3_600_000), []);
  assert.deepEqual(liveMutes([hour], [], NOW), [hour], "a timed mute outlives the episode");
});

test("tomorrow morning is the next local 09:00", () => {
  const at = tomorrowMorningMs(NOW);
  const d = new Date(at);
  const today = new Date(NOW);
  assert.equal(d.getHours(), 9);
  assert.equal(d.getMinutes(), 0);
  assert.ok(at > NOW && at - NOW <= 2 * 86_400_000);
  assert.notEqual(d.getDate(), today.getDate());
  assert.deepEqual(muteFor("n1", mem(1), "until_tomorrow_morning", NOW)!.policy, { kind: "timed", untilMs: at });
});

test("mutes round-trip through storage; malformed entries are dropped", () => {
  const store = memoryStore();
  assert.deepEqual(readMutes(store), []);
  const mutes: HostPressureMute[] = [
    muteFor("n1", mem(1_000), "until_clear", NOW)!,
    muteFor("n2", mem(null), "one_hour", NOW)!,
  ];
  writeMutes(store, mutes);
  assert.deepEqual(readMutes(store), mutes);
  store.setItem(
    HOST_PRESSURE_MUTES_KEY,
    JSON.stringify([
      mutes[0],
      { node: "n1", kind: "io", policy: { kind: "timed", untilMs: 1 } },
      { node: "n1", kind: "cpu", policy: { kind: "forever" } },
      { node: "", kind: "cpu", policy: { kind: "timed", untilMs: 1 } },
    ]),
  );
  assert.deepEqual(readMutes(store), [mutes[0]]);
  store.setItem(HOST_PRESSURE_MUTES_KEY, "{not json");
  assert.deepEqual(readMutes(store), []);
  assert.deepEqual(readMutes(null), []);
});

function agent(address: string, machine: string | null, rssKib: number, live = true): DiscoveredTerminal {
  return {
    address,
    machine,
    name: `agent-${address}`,
    origin: { kind: "external" },
    state: live ? { state: "live", pid: 100 } : { state: "exited", cause: { kind: "code", code: 0 } },
    cwd: "/",
    title: "",
    argv: [],
    labels: {},
    cols: 80,
    rows: 24,
    agent: "claude",
    agent_status: "working",
    telemetry: {
      process_count: 1,
      child_count: 0,
      total_rss_kib: rssKib,
      active_command: null,
      discovery_status: { status: "no_live_pid" },
      session_bytes: null,
      session_mtime_ms: null,
    },
    turn: 0,
    keep: false,
  };
}

test("topOffenders names a Linux node's heaviest live agents under memory pressure only", () => {
  const agents = [
    agent("t1", null, 1_000),
    agent("t2", null, 5_000),
    agent("t3", null, 3_000),
    agent("t4", null, 9_000, false),
    agent("t5", null, 2_000),
    agent("n2/t1", "n2", 8_000),
  ];
  const cp = { name: "control-plane", kind: "control-plane", os: "linux" };
  assert.deepEqual(
    topOffenders(cp, "memory", agents).map((o) => [o.address, o.rssBytes, o.label, o.pid]),
    [
      ["t2", 5_000 * 1024, "agent-t2", 100],
      ["t3", 3_000 * 1024, "agent-t3", 100],
      ["t5", 2_000 * 1024, "agent-t5", 100],
    ],
  );
  assert.deepEqual(
    topOffenders({ name: "n2", kind: "node-v1", os: "linux" }, "memory", agents).map((o) => o.address),
    ["n2/t1"],
  );
  assert.deepEqual(topOffenders(cp, "cpu", agents), [], "no per-agent CPU share to rank by");
  assert.deepEqual(topOffenders(cp, "disk", agents), []);
  assert.deepEqual(topOffenders({ ...cp, os: "darwin" }, "memory", agents), [], "Linux only");
  assert.deepEqual(topOffenders({ ...cp, os: null }, "memory", agents), []);
});
