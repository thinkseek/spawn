// #620: the owner's attention triage (web/src/attentionTriage.ts) and the
// server's bucket as Home reads it (homeModel.ts `attention`).
import assert from "node:assert/strict";
import { test } from "node:test";

import {
  DRAG_IDLE,
  SNOOZE_MS,
  UNDO_MS,
  dragRange,
  dragReducer,
  isUndoShortcut,
  readUndo,
  returnedFromWorking,
  triageBatch,
  triageSections,
  undoLive,
  undoToken,
  type AttentionBucket,
  type DragState,
} from "../src/attentionTriage.ts";
import { HomeSchemaError, normalizeHome } from "../src/homeModel.ts";

const ACTIVE: AttentionBucket = { kind: "active" };
const item = (key: string, session: string | null, attention: AttentionBucket = ACTIVE) => ({
  key,
  session_id: session,
  attention,
});
const agent = (session: string, bucket: "running" | "idle" | "waiting_human" | "unreachable" = "running") => ({
  session_id: session,
  bucket,
});

test("items fall in the server's bucket; running agents with nothing to ask fold under Working", () => {
  const items = [
    item("a", "s1"),
    item("b", "s2", { kind: "snoozed", wake_at_ms: 9 }),
    item("c", "s3", { kind: "settled", settled_at_ms: 3 }),
    item("d", null),
  ];
  const sections = triageSections(items, [agent("s1"), agent("s4"), agent("s5", "idle")], new Set());
  assert.deepEqual(sections.active.map((entry) => entry.key), ["a", "d"]);
  assert.deepEqual(sections.snoozed.map((entry) => entry.key), ["b"]);
  assert.deepEqual(sections.settled.map((entry) => entry.key), ["c"]);
  // s1 asks (its item is active): not Working; s5 is idle: not Working.
  assert.deepEqual(sections.working.map((entry) => entry.session_id), ["s4"]);
});

test("a Working agent that finishes, fails or asks comes back at the top of Active, and stays there while it asks", () => {
  // Read 1: s9 works quietly.
  let wasWorking = new Set(triageSections([], [agent("s9")], new Set()).working.map((entry) => entry.session_id));
  let returned = returnedFromWorking(new Set(), new Set(), new Set());
  // Read 2: s9 failed, its escalation is the newest (last in the server's order).
  const read2 = [item("old1", "s1"), item("old2", "s2"), item("fail", "s9")];
  returned = returnedFromWorking(returned, wasWorking, new Set(["s1", "s2", "s9"]));
  assert.deepEqual([...returned], ["s9"]);
  const sections = triageSections(read2, [agent("s9", "waiting_human")], returned);
  assert.deepEqual(sections.active.map((entry) => entry.key), ["fail", "old1", "old2"]);
  assert.equal(sections.working.length, 0);
  // Read 3: still asking, still on top; read 4: settled, no longer kept.
  wasWorking = new Set();
  returned = returnedFromWorking(returned, wasWorking, new Set(["s1", "s2", "s9"]));
  assert.deepEqual([...returned], ["s9"]);
  returned = returnedFromWorking(returned, wasWorking, new Set(["s1", "s2"]));
  assert.equal(returned.size, 0);
});

test("dragging over three rows settles exactly that contiguous range, in either direction", () => {
  const keys = ["k0", "k1", "k2", "k3", "k4"];
  let state: DragState = dragReducer(DRAG_IDLE, { type: "press", kind: "settle", index: 1 });
  state = dragReducer(state, { type: "enter", index: 2 });
  state = dragReducer(state, { type: "enter", index: 3 });
  assert.deepEqual(dragRange(state, keys), ["k1", "k2", "k3"]);
  assert.deepEqual(triageBatch("settle", dragRange(state, keys)), [
    { target: "k1", to: { kind: "settled" } },
    { target: "k2", to: { kind: "settled" } },
    { target: "k3", to: { kind: "settled" } },
  ]);
  state = dragReducer(state, { type: "enter", index: 0 });
  assert.deepEqual(dragRange(state, keys), ["k0", "k1"]);
  // Release ends the drag (the page sends the range it held, once).
  assert.deepEqual(dragReducer(state, { type: "release" }), DRAG_IDLE);
  // An enter without a press selects nothing; an index past the end is clamped.
  assert.deepEqual(dragReducer(DRAG_IDLE, { type: "enter", index: 2 }), DRAG_IDLE);
  assert.deepEqual(dragRange({ phase: "dragging", kind: "settle", anchor: 3, current: 99 }, keys), ["k3", "k4"]);
});

test("Esc mid-drag cancels atomically: nothing is left to send", () => {
  const keys = ["k0", "k1", "k2"];
  let state: DragState = dragReducer(DRAG_IDLE, { type: "press", kind: "settle", index: 0 });
  state = dragReducer(state, { type: "enter", index: 2 });
  assert.equal(dragRange(state, keys).length, 3);
  state = dragReducer(state, { type: "cancel" });
  assert.deepEqual(state, DRAG_IDLE);
  assert.deepEqual(dragRange(state, keys), []);
});

test("each triage kind makes its batch; a target is sent once", () => {
  assert.deepEqual(triageBatch("snooze", ["a", "a"]), [{ target: "a", to: { kind: "snoozed", for_ms: SNOOZE_MS } }]);
  assert.deepEqual(triageBatch("wake", ["a"]), [{ target: "a", to: { kind: "active" } }]);
  assert.deepEqual(triageBatch("settle", []), []);
});

test("the undo lasts 5 s, carries the server's batch, and Cmd/Ctrl+Z (not Shift or Alt) undoes", () => {
  const undo = [{ target: "a", to: { kind: "active" } as const }];
  const token = undoToken("t1", "settle", ["a"], undo, 1_000);
  assert.equal(token.expiresAtMs, 1_000 + UNDO_MS);
  assert.ok(undoLive(token, 1_000 + UNDO_MS - 1));
  assert.ok(!undoLive(token, 1_000 + UNDO_MS));
  assert.ok(!undoLive(null, 0));
  assert.ok(!undoLive(undoToken("t2", "settle", [], [], 0), 1));
  const key = (key: string, mods: Partial<Record<"metaKey" | "ctrlKey" | "shiftKey" | "altKey", boolean>>) => ({
    key,
    metaKey: false,
    ctrlKey: false,
    shiftKey: false,
    altKey: false,
    ...mods,
  });
  assert.ok(isUndoShortcut(key("z", { metaKey: true })));
  assert.ok(isUndoShortcut(key("Z", { ctrlKey: true })));
  assert.ok(!isUndoShortcut(key("z", {})));
  assert.ok(!isUndoShortcut(key("z", { metaKey: true, shiftKey: true })));
  assert.ok(!isUndoShortcut(key("z", { ctrlKey: true, altKey: true })));
});

test("the triage answer's undo is read strictly: any entry the page cannot send back refuses it all", () => {
  assert.deepEqual(
    readUndo({
      now_ms: 5,
      undo: [
        { target: "a", to: { kind: "settled" } },
        { target: "b", to: { kind: "snoozed", for_ms: 10 } },
        { target: "c", to: { kind: "active" } },
      ],
    }),
    [
      { target: "a", to: { kind: "settled" } },
      { target: "b", to: { kind: "snoozed", for_ms: 10 } },
      { target: "c", to: { kind: "active" } },
    ],
  );
  for (const bad of [
    null,
    {},
    { undo: "x" },
    { undo: [{ target: "a", to: { kind: "pinned" } }] },
    { undo: [{ target: "a", to: { kind: "snoozed" } }] },
    { undo: [{ target: "a", to: { kind: "snoozed", for_ms: 0 } }] },
    { undo: [{ target: 1, to: { kind: "active" } }] },
    { undo: [{ to: { kind: "active" } }] },
  ]) {
    assert.equal(readUndo(bad), null, JSON.stringify(bad));
  }
});

test("Home reads each item's bucket strictly; a server older than #620 sends none: active", async () => {
  const { readFileSync } = await import("node:fs");
  const fixture = JSON.parse(readFileSync(new URL("./fixtures/home-answer.json", import.meta.url), "utf8"));
  const withItems = (attention: unknown) => {
    const home = structuredClone(fixture);
    const [first] = home.action_required.items;
    assert.ok(first, "the fixture has an action item");
    if (attention === undefined) delete first.attention;
    else first.attention = attention;
    return home;
  };
  assert.deepEqual(normalizeHome(withItems(undefined)).action_required.items[0].attention, { kind: "active" });
  assert.deepEqual(
    normalizeHome(withItems({ kind: "snoozed", wake_at_ms: 7 })).action_required.items[0].attention,
    { kind: "snoozed", wake_at_ms: 7 },
  );
  assert.deepEqual(
    normalizeHome(withItems({ kind: "settled", settled_at_ms: 3 })).action_required.items[0].attention,
    { kind: "settled", settled_at_ms: 3 },
  );
  for (const bad of [{ kind: "pinned" }, { kind: "snoozed" }, { kind: "settled", settled_at_ms: "3" }, "settled", null]) {
    assert.throws(() => normalizeHome(withItems(bad)), HomeSchemaError, JSON.stringify(bad));
  }
});
