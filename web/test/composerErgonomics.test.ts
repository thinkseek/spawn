// Unit tests for the composer ergonomics pure module (#617): busy-route
// shortcuts, IME safety, the 32 KiB paste fold, the Prompt Stash and the
// Alt+Up queue recall pick.
//
// Run: `node --test web/test/composerErgonomics.test.ts` (Node 22 type
// stripping).

import assert from "node:assert/strict";
import { test } from "node:test";

import type { AgentQueueItem } from "../src/agent-runtime/types.ts";
import {
  INITIAL_PRIMARY_TRACK,
  PASTE_FOLD_BYTES,
  PROMPT_STASH_LIMIT,
  STOP_SEND_GUARD_MS,
  classifyPaste,
  draftBlocks,
  latestRecallableQueueItem,
  parseStash,
  pushStash,
  releaseSendGuard,
  removeStash,
  resolveComposerKey,
  routeQueueMode,
  sendClickGuarded,
  serializeBlocks,
  splitBlocks,
  trackPrimaryAction,
  type KeyChord,
  type PromptStashEntry,
} from "../src/composerErgonomics.ts";

function chord(partial: Partial<KeyChord> & { key: string }): KeyChord {
  return {
    ctrlKey: false,
    metaKey: false,
    shiftKey: false,
    altKey: false,
    repeat: false,
    composing: false,
    ...partial,
  };
}

const BUSY = { busy: true, draftEmpty: false };
const IDLE = { busy: false, draftEmpty: false };

test("Enter follows the default route; Cmd/Ctrl+Enter steers only while busy", () => {
  const dflt = { kind: "send", route: { kind: "default_auto" } };
  const steer = { kind: "send", route: { kind: "opposite_steer" } };
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter" }), BUSY), dflt);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", ctrlKey: true }), BUSY), steer);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", metaKey: true }), BUSY), steer);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", ctrlKey: true }), IDLE), dflt);
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", shiftKey: true }), BUSY), { kind: "none" });
  assert.deepEqual(resolveComposerKey(chord({ key: "Enter", repeat: true }), BUSY), { kind: "swallow" });
});

test("routes map to queue modes; an exited terminal always queues", () => {
  assert.equal(routeQueueMode({ kind: "default_auto" }, false), "auto");
  assert.equal(routeQueueMode({ kind: "opposite_steer" }, false), "steer");
  assert.equal(routeQueueMode({ kind: "default_auto" }, true), "queue");
  assert.equal(routeQueueMode({ kind: "opposite_steer" }, true), "queue");
});

test("no shortcut fires while an IME composition is in flight", () => {
  const empty = { busy: true, draftEmpty: true };
  for (const c of [
    chord({ key: "Enter", composing: true }),
    chord({ key: "Enter", ctrlKey: true, composing: true }),
    chord({ key: "s", metaKey: true, composing: true }),
    chord({ key: "V", ctrlKey: true, shiftKey: true, composing: true }),
    chord({ key: "ArrowUp", altKey: true, composing: true }),
  ]) {
    assert.deepEqual(resolveComposerKey(c, empty), { kind: "none" }, JSON.stringify(c));
    assert.deepEqual(resolveComposerKey(c, BUSY), { kind: "none" }, JSON.stringify(c));
  }
});

test("Cmd/Ctrl+S stashes a draft and restores on an empty one; plain S is typing", () => {
  assert.deepEqual(resolveComposerKey(chord({ key: "s", ctrlKey: true }), IDLE), { kind: "stash_push" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "s", metaKey: true }), { busy: false, draftEmpty: true }),
    { kind: "stash_restore" },
  );
  assert.deepEqual(resolveComposerKey(chord({ key: "s" }), IDLE), { kind: "none" });
  assert.deepEqual(resolveComposerKey(chord({ key: "S", ctrlKey: true, shiftKey: true }), IDLE), { kind: "none" });
});

test("Alt+Up recalls the queue only from an empty draft", () => {
  assert.deepEqual(
    resolveComposerKey(chord({ key: "ArrowUp", altKey: true }), { busy: true, draftEmpty: true }),
    { kind: "recall_queued" },
  );
  assert.deepEqual(resolveComposerKey(chord({ key: "ArrowUp", altKey: true }), BUSY), { kind: "none" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "ArrowUp" }), { busy: true, draftEmpty: true }),
    { kind: "none" },
  );
});

test("32 KiB paste fold: 32_767 B inline, 32_768 B folds, Cmd/Ctrl+Shift+V forces inline", () => {
  assert.equal(PASTE_FOLD_BYTES, 32_768);
  const below = "a".repeat(32_767);
  const at = "a".repeat(32_768);
  assert.deepEqual(classifyPaste(below, false, "p1"), { kind: "inline" });
  const folded = classifyPaste(at, false, "p2");
  assert.equal(folded.kind, "fold");
  if (folded.kind !== "fold") return;
  assert.equal(folded.block.byteLength, 32_768);
  assert.equal(folded.block.fullText, at);
  assert.equal(folded.block.id, "p2");
  assert.match(folded.block.label, /32\.0 KiB/);
  assert.ok(folded.block.previewHead.length < at.length);
  // Bytes, not characters: 10_923 three-byte chars = 32_769 B fold.
  assert.equal(classifyPaste("中".repeat(10_923), false, "p3").kind, "fold");
  assert.deepEqual(classifyPaste(at, true, "p4"), { kind: "inline" });
  assert.deepEqual(
    resolveComposerKey(chord({ key: "V", metaKey: true, shiftKey: true }), IDLE),
    { kind: "force_inline_paste" },
  );
});

test("blocks serialize to the full text and split back losslessly", () => {
  const fold = classifyPaste("x\n".repeat(20_000), false, "f");
  assert.equal(fold.kind, "fold");
  if (fold.kind !== "fold") return;
  const blocks = draftBlocks("see the log:", [fold.block]);
  assert.equal(serializeBlocks(blocks), `see the log:\n\n${fold.block.fullText}`);
  assert.equal(serializeBlocks(draftBlocks("  ", [fold.block])), fold.block.fullText);
  assert.deepEqual(splitBlocks(blocks), { text: "see the log:", folds: [fold.block] });
});

function entry(n: number): PromptStashEntry {
  return {
    id: `e${n}`,
    sessionScope: n % 2 === 0 ? "node/t1" : null,
    blocks: [{ kind: "inline_text", text: `draft ${n}` }],
    createdAtMs: n,
  };
}

test("Prompt Stash is LIFO, capped at 50, deletes single entries and survives a reload", () => {
  let stash: PromptStashEntry[] = [];
  for (let n = 1; n <= PROMPT_STASH_LIMIT + 5; n += 1) stash = pushStash(stash, entry(n));
  assert.equal(stash.length, PROMPT_STASH_LIMIT);
  assert.equal(stash[0].id, "e55");
  assert.equal(stash.at(-1)?.id, "e6");
  stash = removeStash(stash, "e54");
  assert.deepEqual(stash.slice(0, 2).map((e) => e.id), ["e55", "e53"]);
  const reloaded = parseStash(JSON.stringify(stash));
  assert.deepEqual(reloaded, stash);
  assert.equal(serializeBlocks(reloaded[0].blocks), "draft 55");
});

test("a malformed persisted stash is dropped, never thrown", () => {
  assert.deepEqual(parseStash(null), []);
  assert.deepEqual(parseStash("{oops"), []);
  assert.deepEqual(parseStash('{"id":1}'), []);
  assert.deepEqual(
    parseStash(JSON.stringify([entry(1), { id: "bad", blocks: [{ kind: "html" }] }])),
    [entry(1)],
  );
});

function item(id: number, status: AgentQueueItem["status"], created: number): AgentQueueItem {
  return {
    id,
    terminal_address: "node/t1",
    agent_id: "a",
    session_id: "s",
    managed_session_id: null,
    idempotency_key: `k${id}`,
    mode: "queue",
    text: `item ${id}`,
    position: id,
    status,
    principal: "p",
    revision: 1,
    error: null,
    created_at_ms: created,
    updated_at_ms: created,
    claimed_at_ms: null,
    lease_ms: 0,
    delivered_at_ms: null,
  };
}

test("Alt+Up recall picks the newest queued item and never replaces an edit in progress", () => {
  const items = [
    item(1, "queued", 100),
    item(2, "delivering", 400),
    item(3, "queued", 300),
    item(4, "delivered", 500),
    item(5, "failed", 600),
  ];
  assert.equal(latestRecallableQueueItem(items, null)?.id, 3);
  assert.equal(latestRecallableQueueItem([item(7, "queued", 1), item(8, "queued", 1)], null)?.id, 8);
  assert.equal(latestRecallableQueueItem(items, 1), null);
  assert.equal(latestRecallableQueueItem([item(2, "delivering", 1)], null), null);
});

test("Send ignores clicks for 500 ms after Stop turns back into Send", () => {
  assert.equal(STOP_SEND_GUARD_MS, 500);
  // A first Send (never Stop before) is not guarded.
  assert.equal(sendClickGuarded(INITIAL_PRIMARY_TRACK, 0), false);
  const stop = trackPrimaryAction(INITIAL_PRIMARY_TRACK, "stop", true, 1_000);
  assert.equal(sendClickGuarded(stop, 1_100), false);
  // Typing a draft while the agent works swaps Stop for Send: no guard.
  assert.equal(sendClickGuarded(trackPrimaryAction(stop, "send", true, 1_500), 1_500), false);
  // The interrupt lands: the agent stops working and Stop turns into Send.
  const send = trackPrimaryAction(stop, "send", false, 2_000);
  assert.equal(sendClickGuarded(send, 2_000), true);
  assert.equal(sendClickGuarded(send, 2_499), true);
  assert.equal(sendClickGuarded(send, 2_500), false);
  // Editing the draft releases it early.
  assert.equal(sendClickGuarded(releaseSendGuard(send), 2_100), false);
  // The same role again keeps the moment it flipped.
  assert.equal(trackPrimaryAction(send, "send", false, 2_400), send);
});
