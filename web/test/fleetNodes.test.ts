// Fleet, nodes, ordering, hardware, link-health, and host-pressure contracts.
import assert from "node:assert/strict";
import { test } from "node:test";
import "./harness/tsxLoader.ts";
import * as O from "../src/ordering.ts";
import * as N from "../src/nodes.ts";
import * as H from "../src/hardware.ts";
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
