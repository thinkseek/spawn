// Agent-runtime contract: token roles, address grammar, wire decoders,
// SGR spans, policy guards and reducers over the production module.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  agentActionUrl,
  agentSnapshotUrl,
  agentsListUrl,
  evaluateActionCapabilities,
  parseStyledLine,
  parseTuiActionOutcome,
  parseTuiSnapshot,
  reduceSnapshot,
  validateTerminalAddress,
  visibleAgentsForRole,
  mergeLiveAgentsIntoSummary,
} from "../src/agentRuntime.ts";
import { classifyTokenRole } from "../src/token.ts";
import * as RT from "../src/agentRuntime.ts";
import type { TuiSnapshot } from "../src/agentRuntime.ts";

const sig = "a".repeat(43);
test("token roles: sv1 viewer vs operator", () => {
  assert.deepEqual(classifyTokenRole(`sv1.1800000000.${sig}`), { kind: "viewer", expiresAtMs: 1_800_000_000_000 });
  for (const op of [null, "admin-master", "sv1.0123." + sig, "sv1.1800000000.short", "sv2.1800000000." + sig])
    assert.deepEqual(classifyTokenRole(op), { kind: "operator" });
});

test("terminal address grammar + 256 UTF-8-byte cap", () => {
  assert.equal(validateTerminalAddress("t1"), true);
  assert.equal(validateTerminalAddress("n252/t7"), true);
  for (const bad of ["", "/", "/t1", "t1/", "n252//t7", "..", "n252/..", "./t1", "a/b/c", "t 1", "t1\n",
    "t?1", "t#1", "t%1", "t\\1", "n252/t?7", "t\x001", "t\x071", "t\x7f1", "t\t1", " t1"])
    assert.equal(validateTerminalAddress(bad), false, bad);
  assert.equal(validateTerminalAddress("a".repeat(256)), true);
  assert.equal(validateTerminalAddress("a".repeat(257)), false);
  assert.equal(validateTerminalAddress("中".repeat(85)), true);
  assert.equal(validateTerminalAddress("中".repeat(86)), false);
  assert.equal(validateTerminalAddress(`n252/${"a".repeat(251)}`), true);
  assert.equal(validateTerminalAddress(`n252/${"a".repeat(252)}`), false);
  assert.equal(agentsListUrl(false), "/api/agents");
  assert.equal(agentsListUrl(true), "/api/agents?all=true");
  assert.equal(agentSnapshotUrl("n252/t7"), "/api/agents/n252%2Ft7/snapshot");
  assert.equal(agentActionUrl("n252/t7"), "/api/agents/n252%2Ft7/action");
  assert.throws(() => agentSnapshotUrl("../x"));
});

function styledSnap(address = "t1", guard = "0x1122334455667788"): TuiSnapshot {
  return {
    address, cols: 120, rows: 40, live_state: { state: "live", pid: 202 }, title: "menu",
    fidelity: { fidelity: "styled_vt", cursor: { row: 3, col: 4 }, alt_screen: true,
      styled_lines: ["Choose backend:", "\u001b[7m❯ 1. First\u001b[27m", "  2. Second"] },
    plain_lines: ["Choose backend:", "❯ 1. First", "  2. Second"],
    agent: "claude", agent_status: "blocked", rule: "question_menu", blocker_visible: true,
    choices: [
      { index: 1, label: "First", selected: true, line_index: 1 },
      { index: 2, label: "Second", selected: false, line_index: 2 },
    ], guard,
  } as unknown as TuiSnapshot;
}
function plainSnap(address = "n252/t7"): TuiSnapshot {
  return {
    address, cols: 100, rows: 30, live_state: { state: "live", pid: 777 }, title: null,
    fidelity: { fidelity: "plain_text_only", read_mode: { mode: "stitched" }, complete: false, why: "blocked" },
    plain_lines: ["Select:", "1. One"], agent: null, agent_status: "unknown", rule: null,
    blocker_visible: false, choices: [], guard: "0xaabbccddeeff0011",
  } as unknown as TuiSnapshot;
}

test("wire snapshot decoders strict", () => {
  const s = parseTuiSnapshot(styledSnap());
  assert.equal(s.fidelity.fidelity, "styled_vt");
  assert.deepEqual(s.fidelity.cursor, { row: 3, col: 4 });
  assert.equal(s.guard, "0x1122334455667788");
  assert.throws(() => parseTuiSnapshot({ ...styledSnap(), guard: "bad" }));
  assert.throws(() => parseTuiSnapshot({ ...styledSnap(), fidelity: { fidelity: "nope" } }));
  const p = parseTuiSnapshot(plainSnap());
  assert.equal(p.fidelity.fidelity, "plain_text_only");
  const out = parseTuiActionOutcome({ outcome_kind: "interrupted", outcome: { outcome: "stopped" }, key_sent: "esc" });
  assert.equal(out.outcome_kind, "interrupted");
  const waited = parseTuiActionOutcome({ outcome_kind: "waited", terminal: "t1", reason: { kind: "exit", cause: { kind: "signal", signal: 15 } }, status: null, turn: 9 });
  assert.equal(waited.reason.kind, "exit");
});

test("parseStyledLine extracts bold/inverse/fg and strips escapes", () => {
  const spans = parseStyledLine("\u001b[1;7mSelected\u001b[27m \u001b[32mOK\u001b[0m\u001b[?25h");
  assert.deepEqual(spans.map((s) => ({ text: s.text, bold: s.bold, inverse: s.inverse, fg: s.fg })), [
    { text: "Selected", bold: true, inverse: true, fg: null },
    { text: " ", bold: true, inverse: false, fg: null },
    { text: "OK", bold: true, inverse: false, fg: "success" },
  ]);
});

test("snapshot address scoping, action guards and role visibility", () => {
  const snap = styledSnap("t1");
  const ready = { kind: "ready" as const, address: "t1", snapshot: snap, capturedAtMs: 1000 };
  assert.equal(RT.snapshotFromState(ready, "t1"), snap);
  assert.equal(RT.snapshotFromState(ready, "t2"), null);
  assert.equal(RT.snapshotFromState(ready, null), null);
  const caps = evaluateActionCapabilities({ kind: "operator" } as never, false, ready, "t2");
  assert.equal(caps.canMutate, false);
  assert.equal(caps.guarded.allowed, false);
  assert.equal(reduceSnapshot(ready, { type: "cleared" }).kind, "idle");
  const managed = { address: "a", origin: { kind: "spawn_managed", owner_session: "s1", terminal_name: "a", workspace: null }, labels: {}, state: { state: "live", pid: 1 }, agent: "claude", agent_status: "working" } as never;
  const external = { address: "b", origin: { kind: "external" }, labels: {}, state: { state: "live", pid: 2 }, agent: null, agent_status: "idle" } as never;
  const t3 = { address: "n1/t3", origin: { kind: "external" }, labels: { "spawn.source": "t3_code" }, state: { state: "live", pid: 3 }, agent: "codex", agent_status: "working", agent_phase: "working" } as never;
  const pa = { address: "n1/pa", origin: { kind: "external" }, labels: { "spawn.source": "pa_wal" }, state: { state: "live", pid: 4 }, agent: null, agent_status: "idle" } as never;
  const identified = { address: "n1/c1", origin: { kind: "external" }, labels: {}, state: { state: "live", pid: 5 }, agent: "claude", agent_status: "blocked" } as never;
  const guardian = { address: "n1/g1", origin: { kind: "spawn_managed", owner_session: "session_guardian_n1", terminal_name: "g1", workspace: null }, labels: { spawn_role: "node_guardian" }, state: { state: "live", pid: 6 }, agent: "claude", agent_status: "idle" } as never;
  assert.deepEqual(
    visibleAgentsForRole([managed, external, t3, pa, identified], { kind: "viewer", expiresAtMs: 9e12 }).map((a) => a.address),
    ["a", "n1/t3", "n1/pa", "n1/c1"],
  );
  assert.equal(visibleAgentsForRole([managed, external, t3, pa, identified], { kind: "operator" }).length, 5);
  const merged = mergeLiveAgentsIntoSummary(
    { running: 0, idle: 0, waiting_human: 0, total: 1, items: [{ session_id: "s1" }] },
    [managed, external, t3, pa, identified, guardian],
    { kind: "viewer", expiresAtMs: 9e12 },
  );
  assert.deepEqual(
    { running: merged.running, idle: merged.idle, waiting_human: merged.waiting_human, total: merged.total },
    { running: 1, idle: 1, waiting_human: 1, total: 4 },
  );
  const held = { address: "t1", snapshot: snap, seq: 3 };
  assert.equal(RT.isStaleSnapshotFetch(held, "t1", 2), true);
  assert.equal(RT.isStaleSnapshotFetch(held, "t1", 3), false);
  assert.equal(RT.isStaleSnapshotFetch(held, "t2", 1), false);
  assert.equal(RT.snapshotPredatesAction(held, 3), true);
});
