// S2C folded agent-runtime contract: token roles, address grammar, wire
// decoders, SGR spans, key chords/direct-key queue, choice/footer grammar,
// policy guards and reducers — dense tables over the real module.
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  agentActionUrl, agentEventsUrl, agentSnapshotUrl, agentsListUrl, buildSendKeysAction,
  capabilitiesOfLatestSnapshot, choiceClickChords, choiceFooterRange, defaultSendPolicyMode,
  describeAgentHealth, describeQueueLease, describeQueueMode, describeQueueStatus,
  describeSessionDiscovery, directKeyFromEvent, directKeyToAction, DIRECT_KEY_QUEUE_MAX,
  EMPTY_DIRECT_KEY_QUEUE, enqueueDirectKey, evaluateActionCapabilities, isValidScreenGuard,
  normalizeKeyChord, parseChoiceFooterRange, parseKeyChordList, parseStyledLine,
  parseTuiActionOutcome, parseTuiSnapshot, pinnedGuardRefusal, reduceSnapshot, resetDirectKeyQueue,
  takeDirectKeyBatch, validateAfterKey, validateTerminalAddress, visibleAgentsForRole,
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
    "t?1", "t#1", "t%1", "t\\1", "n252/t?7", "t\x001", "t\x071", "t\x7f1", "t\u009f1", "t\t1", " t1"])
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

test("key chord normalization and guard validation", () => {
  assert.equal(normalizeKeyChord("Control+Shift+Tab"), "ctrl+shift+tab");
  assert.equal(normalizeKeyChord("digit3"), "3");
  assert.equal(normalizeKeyChord("backslash"), "\\");
  assert.equal(normalizeKeyChord("bad+bad+a"), null);
  assert.equal(normalizeKeyChord("ctrl+ctrl+c"), null);
  assert.deepEqual(parseKeyChordList("down, enter"), { ok: true, keys: ["down", "enter"] });
  assert.equal(parseKeyChordList("   ").ok, false);
  assert.equal(parseKeyChordList("down invalid_key").ok, false);
  assert.equal(isValidScreenGuard("0x0123abcd"), true);
  assert.equal(isValidScreenGuard("not-a-guard"), false);
  assert.equal(validateAfterKey("123"), true);
  assert.equal(validateAfterKey(""), false);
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
const loadState = (snapshot: TuiSnapshot) => ({ kind: "ready" as const, address: snapshot.address, snapshot, capturedAtMs: 1000 });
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

const FOOTER = "Select with numbers [1-3]. Then Enter to submit or Escape to cancel:";
test("choice footer range grammar mirrors Rust", () => {
  assert.deepEqual(parseChoiceFooterRange(FOOTER), { lo: 1, hi: 3 });
  assert.deepEqual(parseChoiceFooterRange("Select with numbers [1-9]. Then Enter to submit or Escape to cancel:"), { lo: 1, hi: 9 });
  assert.equal(parseChoiceFooterRange("Select numbers [1-3] to choose"), null);
  assert.equal(parseChoiceFooterRange("Select with numbers []. Then Enter to submit or Escape to cancel:"), null);
  assert.deepEqual(choiceFooterRange(["box", FOOTER, ""]), { lo: 1, hi: 3 });
  assert.equal(choiceFooterRange([FOOTER, "later line"]), null);
  assert.equal(choiceFooterRange([]), null);
});

test("default send policy binds styled screens; plain/empty stay when_unblocked", () => {
  assert.equal(defaultSendPolicyMode(null), "when_unblocked");
  assert.equal(defaultSendPolicyMode(plainSnap()), "when_unblocked");
  assert.equal(defaultSendPolicyMode(styledSnap()), "only_if_guard");
  assert.equal(defaultSendPolicyMode({ ...styledSnap(), agent_status: "idle", choices: [] }), "only_if_guard");
});

test("pinnedGuardRefusal accepts matching guard, refuses moved/withheld", () => {
  const caps = evaluateActionCapabilities({ kind: "operator" } as never, false, loadState(styledSnap()), "t1");
  const expected = caps.guarded.allowed ? caps.guarded.guard : null;
  assert.equal(pinnedGuardRefusal(caps, expected, "changed"), null);
  const moved = pinnedGuardRefusal(caps, "wrong-guard", "Screen changed");
  assert.deepEqual(moved, { ok: false, message: "Screen changed" });
});

test("directKeyFromEvent closed decision table", () => {
  for (const ev of [{ key: "a", isComposing: true }, { key: "k", metaKey: true }, { key: "x", altKey: true },
    { key: "Shift" }, { key: "Control" }, { key: "CapsLock" }, { key: "Dead" }, { key: "F13" }, { key: "constructor" }])
    assert.equal(directKeyFromEvent(ev as never), null, JSON.stringify(ev));
  assert.deepEqual(directKeyFromEvent({ key: "Enter" }), { kind: "send_key", key: "enter" });
  assert.deepEqual(directKeyFromEvent({ key: "ArrowUp" }), { kind: "send_key", key: "up" });
  assert.deepEqual(directKeyFromEvent({ key: " " }), { kind: "send_key", key: "space" });
  assert.deepEqual(directKeyFromEvent({ key: "Escape" }), { kind: "exit" });
  assert.equal(directKeyFromEvent({ key: "Escape", shiftKey: true }), null);
  assert.equal(directKeyFromEvent({ key: "Tab", shiftKey: true }), null);
  assert.deepEqual(directKeyFromEvent({ key: "c", ctrlKey: true }), { kind: "interrupt" });
  assert.equal(directKeyFromEvent({ key: "c", ctrlKey: true }, true), null);
  assert.equal(directKeyFromEvent({ key: "v", ctrlKey: true }), null);
  assert.deepEqual(directKeyFromEvent({ key: "d", ctrlKey: true }), { kind: "send_key", key: "ctrl+d" });
  assert.equal(directKeyFromEvent({ key: "c", ctrlKey: true, altKey: true }), null);
});

const nk = (key: string) => ({ kind: "send_key", key }) as never;
const INT = { kind: "interrupt" } as never;
test("direct key queue FIFO batching and 64 cap", () => {
  let q = EMPTY_DIRECT_KEY_QUEUE;
  for (const input of [nk("up"), nk("up"), INT, nk("enter"), INT, nk("tab")]) {
    const r = enqueueDirectKey(q, "t1", input); assert.equal(r.accepted, true); q = r.queue;
  }
  assert.equal(q.pending.length, 6);
  const first = takeDirectKeyBatch(q, "t1");
  assert.deepEqual(first.next?.batch, { kind: "send_keys", keys: ["up", "up"] });
  assert.equal(takeDirectKeyBatch(EMPTY_DIRECT_KEY_QUEUE, "t1").next, null);
  let full = EMPTY_DIRECT_KEY_QUEUE;
  for (let i = 0; i < DIRECT_KEY_QUEUE_MAX; i += 1) { const r = enqueueDirectKey(full, "t1", nk(i % 2 ? "down" : "up")); full = r.queue; }
  assert.equal(full.pending.length, 64);
  const over = enqueueDirectKey(full, "t1", nk("enter"));
  assert.equal(over.accepted, false);
  const reset = resetDirectKeyQueue(full);
  assert.equal(reset.pending.length, 0);
});

test("directKeyToAction guards styled, fails closed plain/viewer/exited", () => {
  const role = { kind: "operator" } as never;
  const caps = evaluateActionCapabilities(role, false, loadState(styledSnap()), "t1");
  assert.equal(RT.directKeyboardSupport(caps), "keys");
  assert.deepEqual(directKeyToAction(INT, caps), { ok: true, action: { action: "interrupt", timeout_ms: 5000 } });
  const sent = directKeyToAction({ kind: "send_keys", keys: ["enter"] } as never, caps);
  assert.equal(sent.ok, true);
  if (sent.ok) assert.equal(sent.action.action, "send_keys");
  const plainCaps = evaluateActionCapabilities(role, false, loadState(plainSnap()), "n252/t7");
  assert.equal(RT.directKeyboardSupport(plainCaps), "interrupt_only");
  assert.equal(directKeyToAction({ kind: "send_keys", keys: ["enter"] } as never, plainCaps).ok, false);
  assert.equal(directKeyToAction(INT, plainCaps).ok, true);
  const exited = styledSnap(); (exited.live_state as { state: string }).state = "exited";
  const exitCaps = evaluateActionCapabilities(role, false, loadState(exited), "t1");
  assert.equal(RT.directKeyboardSupport(exitCaps), "none");
  assert.equal(directKeyToAction(INT, exitCaps).ok, false);
  assert.equal(buildSendKeysAction({ keys: ["down", "enter"], useGuard: true, capabilities: caps }).ok, true);
});

test("snapshotFromState address scoping and identity", () => {
  const snap = styledSnap("t1");
  const ready = { kind: "ready" as const, address: "t1", snapshot: snap, capturedAtMs: 1000 };
  assert.equal(RT.snapshotFromState(ready, "t1"), snap);
  assert.equal(RT.snapshotFromState(ready, "t2"), null);
  assert.equal(RT.snapshotFromState(ready, null), null);
  const caps = evaluateActionCapabilities({ kind: "operator" } as never, false, ready, "t2");
  assert.equal(caps.canMutate, false);
  assert.equal(caps.guarded.allowed, false);
  assert.equal(reduceSnapshot(ready, { type: "cleared" }).kind, "idle");
  const managed = { address: "a", origin: { kind: "spawn_managed" } } as never;
  const external = { address: "b", origin: { kind: "external" } } as never;
  assert.equal(visibleAgentsForRole([managed, external], { kind: "viewer", expiresAtMs: 9e12 }).length, 1);
  assert.equal(visibleAgentsForRole([managed, external], { kind: "operator" }).length, 2);
});

test("observability formatters are total with locale labels", () => {
  assert.equal(RT.formatRssKib(512), "512 KiB");
  assert.equal(RT.formatRssKib(150 * 1024), "150 MiB");
  assert.equal(RT.formatTokenCount(12_400), "12.4k");
  assert.equal(RT.formatDurationCompact(320_000), "5m 20s");
  for (const h of [{ health: "healthy" }, { health: "busy" }, { health: "blocked", rule: "q" }, { health: "exited" }]) {
    assert.ok(describeAgentHealth(h as never, "zh").label.length > 0);
    assert.ok(describeAgentHealth(h as never, "en").label.length > 0);
  }
  assert.ok(describeSessionDiscovery({ status: "attached" } as never, "zh").label);
  for (const s of ["queued", "delivering", "delivered", "cancelled", "failed"] as const)
    assert.ok(describeQueueStatus(s, "en").label, s);
  assert.equal(describeQueueLease({ status: "queued", claimed_at_ms: null, lease_ms: 5000 } as never, 1000, "en"), null);
  assert.ok(describeQueueLease({ status: "delivering", claimed_at_ms: 1000, lease_ms: 5000 } as never, 2000, "en") !== null);
  assert.equal(describeQueueMode("steer", "en").label, "steer");
});

test("agentRuntime URL builders and queue validators enforce contracts", () => {
  assert.equal(RT.agentEventsUrl("t1"), "/api/agents/t1/events");
  assert.equal(RT.agentQueueListUrl("t1"), "/api/agents/t1/queue");
  assert.equal(RT.agentQueueItemUrl("t1", 7), "/api/agents/t1/queue/7");
  assert.equal(RT.agentQueueReorderUrl("t1", 7), "/api/agents/t1/queue/7/reorder");
  assert.equal(RT.agentQueuePromoteUrl("t1", 7), "/api/agents/t1/queue/7/promote");
  assert.equal(RT.agentQueueRequeueUrl("t1", 7), "/api/agents/t1/queue/7/requeue");
  assert.equal(RT.agentQueueDrainUrl("t1"), "/api/agents/t1/queue/drain");
  assert.equal(RT.agentEventsSyncUrl("t1"), "/api/agents/t1/events/sync");
  assert.deepEqual(RT.validateQueueText("hello"), { ok: true });
  assert.equal(RT.validateQueueText("   ").ok, false);
  assert.equal(RT.validateQueueItemId(5), true);
  assert.equal(RT.validateQueueItemId(0), false);
  assert.deepEqual(RT.validateQueueKey("k-1"), { ok: true });
  assert.ok(RT.generateQueueIdempotencyKey().length >= 8);
  assert.equal(RT.freshQueueKey().origin, "auto");
  assert.ok(RT.freshQueueKey().key.length >= 8);
  const held = { address: "t1", snapshot: styledSnap("t1"), seq: 3 };
  assert.equal(RT.isStaleSnapshotFetch(held, "t1", 2), true);
  assert.equal(RT.isStaleSnapshotFetch(held, "t1", 3), false);
  assert.equal(RT.isStaleSnapshotFetch(held, "t2", 1), false);
});
