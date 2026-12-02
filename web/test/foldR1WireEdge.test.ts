import assert from "node:assert/strict";
import { test } from "node:test";

import {
  applyR1WireEdgeEvent,
  defaultWireBoard,
  dslDeepEq,
  isR1WireEdgeEvent,
  WIRE_PHASE_VALUES,
  type R1WireEdgeEvent,
  type WireBoard,
} from "../src/generated/folds/r1_wire_edge.ts";

// Raw wire fixtures use the DSL's CamelCase spellings on every target
// (Rust `#[serde(rename = "workStarted")]`, SQL `payload ->> E'taskId'`).
const workStartedFull = {
  kind: "workStarted",
  taskId: 42,
  workLabel: "Main Board",
  altLabel: "primary",
  note: "hello",
  tags: ["a", "b"],
} satisfies R1WireEdgeEvent;

const workStartedNullAlt = {
  kind: "workStarted",
  taskId: 42,
  workLabel: "Main Board",
  altLabel: null,
  tags: [],
} satisfies R1WireEdgeEvent;

function started(overrides: Record<string, unknown> = {}): Record<string, unknown> {
  return { ...workStartedFull, ...overrides };
}

test("r1_wire_edge phase enum wire values are snake_case on the TS side", () => {
  assert.deepEqual([...WIRE_PHASE_VALUES], ["idle", "working", "done"]);
  const board = defaultWireBoard();
  assert.equal(board.phase, "idle");
});

test("r1_wire_edge validator accepts every well-formed camelCase variant", () => {
  const valid: unknown[] = [
    workStartedFull,
    workStartedNullAlt,
    // `note` is the `optional` keyword field: absent / undefined / null / string.
    started({ note: undefined }),
    started({ note: null }),
    started({ note: "" }),
    { kind: "retagged", tags: ["x", "y"] },
    { kind: "retagged", tags: [] },
    { kind: "noteSeen" },
    { kind: "noteSeen", note: "n" },
    { kind: "noteSeen", note: null },
    { kind: "relabel", newLabel: "new" },
    { kind: "clearLabel" },
  ];
  for (const event of valid) {
    assert.equal(isR1WireEdgeEvent(event), true, `accepted ${JSON.stringify(event)}`);
  }
});

test("r1_wire_edge validator rejects non-objects, unknown and snake_case kinds", () => {
  assert.equal(isR1WireEdgeEvent(null), false);
  assert.equal(isR1WireEdgeEvent(undefined), false);
  assert.equal(isR1WireEdgeEvent("workStarted"), false);
  assert.equal(isR1WireEdgeEvent(42), false);
  assert.equal(isR1WireEdgeEvent({}), false);
  assert.equal(isR1WireEdgeEvent({ kind: "bogus" }), false);
  assert.equal(isR1WireEdgeEvent({ kind: null }), false);
  // The raw wire name is CamelCase; a snake_case spelling must not validate.
  assert.equal(isR1WireEdgeEvent({ kind: "work_started" }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "clear_label" }), false);
});

test("r1_wire_edge altLabel is a required explicit Option key with null/string value", () => {
  // The key MUST be present (hasOwnProperty); this is the three-way
  // distinction from the `note?` optional-keyword field.
  assert.equal(
    isR1WireEdgeEvent(started({ altLabel: "alt" })),
    true,
    "altLabel string accepted",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ altLabel: null })),
    true,
    "altLabel null accepted",
  );
  const missing = { ...workStartedFull };
  delete (missing as Record<string, unknown>).altLabel;
  assert.equal(
    isR1WireEdgeEvent(missing),
    false,
    "missing required explicit Option key is rejected by the TS validator",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ altLabel: undefined })),
    false,
    "explicit undefined for a required Option key is rejected",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ altLabel: 7 })),
    false,
    "altLabel must be null or a string",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ altLabel: {} })),
    false,
    "altLabel object is rejected",
  );
});

test("r1_wire_edge note optional field accepts absent/undefined/null/string only", () => {
  assert.equal(isR1WireEdgeEvent(started()), true);
  assert.equal(isR1WireEdgeEvent(started({ note: "x" })), true);
  assert.equal(isR1WireEdgeEvent(started({ note: null })), true);
  assert.equal(isR1WireEdgeEvent(started({ note: undefined })), true);
  assert.equal(isR1WireEdgeEvent(started({ note: 1 })), false);
  assert.equal(isR1WireEdgeEvent(started({ note: ["x"] })), false);
  assert.equal(isR1WireEdgeEvent({ kind: "noteSeen", note: 42 }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "noteSeen", note: false }), false);
});

test("r1_wire_edge taskId enforces integer type and the shared safe-integer domain", () => {
  assert.equal(isR1WireEdgeEvent(started({ taskId: 1 })), true);
  assert.equal(
    isR1WireEdgeEvent(started({ taskId: Number.MAX_SAFE_INTEGER })),
    true,
    "upper safe boundary accepted",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ taskId: Number.MIN_SAFE_INTEGER })),
    true,
    "lower safe boundary accepted",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ taskId: Number.MAX_SAFE_INTEGER + 1 })),
    false,
    "2^53 is outside the shared safe-integer range",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ taskId: Number.MIN_SAFE_INTEGER - 1 })),
    false,
    "-2^53 is outside the shared safe-integer range",
  );
  assert.equal(
    isR1WireEdgeEvent(started({ taskId: 9223372036854775808 })),
    false,
    "i64::MAX+1 literal must be rejected cleanly, not coerced",
  );
  assert.equal(isR1WireEdgeEvent(started({ taskId: 1.5 })), false, "float rejected");
  assert.equal(isR1WireEdgeEvent(started({ taskId: Number.NaN })), false, "NaN rejected");
  assert.equal(isR1WireEdgeEvent(started({ taskId: "42" })), false, "numeric string rejected");
  assert.equal(isR1WireEdgeEvent(started({ taskId: null })), false, "null rejected for Int");
});

test("r1_wire_edge string and list fields enforce their types", () => {
  assert.equal(isR1WireEdgeEvent(started({ workLabel: 7 })), false);
  assert.equal(isR1WireEdgeEvent(started({ workLabel: null })), false);
  assert.equal(isR1WireEdgeEvent(started({ tags: "a,b" })), false);
  assert.equal(isR1WireEdgeEvent(started({ tags: [1] })), false);
  assert.equal(isR1WireEdgeEvent(started({ tags: ["ok", null] })), false);
  assert.equal(isR1WireEdgeEvent(started({ tags: [["nested"]] })), false);
  assert.equal(isR1WireEdgeEvent({ kind: "retagged", tags: ["a", 2] }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "retagged", tags: null }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "relabel", newLabel: 9 }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "relabel" }), false);
});

test("defaultWireBoard coerces concrete defaults into the Option-shaped state", () => {
  const board = defaultWireBoard();
  assert.deepEqual(board, {
    phase: "idle",
    label: "ready",
    ev: null,
    ev_collision_probe: 0,
    p_count: 0,
    count: 0,
    order: 0,
    tag_list: null,
    dollar_probe: "$spawn_dsl_0$",
  });
  // Every call yields an independent mutable state object.
  assert.notEqual(defaultWireBoard(), defaultWireBoard());
});

test("dslDeepEq is structural for primitives, arrays and objects", () => {
  assert.equal(dslDeepEq(1, 1), true);
  assert.equal(dslDeepEq("a", "a"), true);
  assert.equal(dslDeepEq(null, null), true);
  assert.equal(dslDeepEq(undefined, undefined), true);
  assert.equal(dslDeepEq(1, "1"), false);
  assert.equal(dslDeepEq(true, 1), false);
  assert.equal(dslDeepEq(null, []), false);
  assert.equal(dslDeepEq([], null), false);
  assert.equal(dslDeepEq(["a", "b"], ["a", "b"]), true);
  assert.equal(dslDeepEq(["a", "b"], ["b", "a"]), false);
  assert.equal(dslDeepEq(["a"], ["a", "b"]), false);
  assert.equal(dslDeepEq([1, [2, 3]], [1, [2, 3]]), true);
  assert.equal(dslDeepEq([1, [2, 3]], [1, [2, 4]]), false);
  assert.equal(dslDeepEq({ a: 1, b: [2] }, { b: [2], a: 1 }), true);
  assert.equal(dslDeepEq({ a: 1 }, { a: 1, b: 2 }), false);
  assert.equal(dslDeepEq({ a: 1 }, { a: 2 }), false);
  // Same reference short-circuits even for exotic values.
  const shared = { nested: [1, 2] };
  assert.equal(dslDeepEq(shared, shared), true);
});

test("workStarted applies the full simultaneous assignment sequence once", () => {
  const initial = defaultWireBoard();
  const event: R1WireEdgeEvent = {
    kind: "workStarted",
    taskId: 42,
    workLabel: "Main Board",
    altLabel: "primary",
    note: "hello",
    tags: ["a", "b"],
  };
  const next = applyR1WireEdgeEvent(initial, event);
  assert.notEqual(next, initial, "passing guard returns a new state");
  assert.deepEqual(next, {
    phase: "working",
    label: "Main Board",
    ev: "hello",
    ev_collision_probe: 42,
    p_count: 42,
    count: 42,
    order: 42,
    tag_list: ["a", "b"],
    dollar_probe: "$spawn_dsl_0$",
  });
  // The input state is not mutated.
  assert.equal(initial.label, "ready");
  assert.equal(initial.phase, "idle");
  assert.deepEqual(initial.tag_list, null);

  // The `state.label == "ready"` guard is one-shot: a second workStarted
  // while the label is the event's workLabel is ignored by reference.
  const second = applyR1WireEdgeEvent(next, {
    kind: "workStarted",
    taskId: 43,
    workLabel: "Second Board",
    altLabel: null,
    tags: ["c"],
  });
  assert.equal(second, next, "guarded-out event returns the same state reference");
  assert.equal(second.label, "Main Board");
  assert.equal(second.count, 42);
  assert.deepEqual(second.tag_list, ["a", "b"]);
});

test("workStarted normalizes an absent note to null via ?? null", () => {
  const next = applyR1WireEdgeEvent(defaultWireBoard(), workStartedNullAlt);
  assert.equal(next.ev, null);
  assert.equal(next.label, "Main Board");
  assert.equal(next.phase, "working");
});

test("retagged guard uses structural list equality", () => {
  const startedBoard = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "workStarted",
    taskId: 1,
    workLabel: "L",
    altLabel: null,
    tags: ["a", "b"],
  });

  // Equal content in a fresh array instance passes the deep-equality guard.
  const retaggedSame = applyR1WireEdgeEvent(startedBoard, {
    kind: "retagged",
    tags: ["a", "b"],
  });
  assert.notEqual(retaggedSame, startedBoard);
  assert.deepEqual(retaggedSame.tag_list, ["a", "b"]);
  assert.notEqual(retaggedSame.tag_list, startedBoard.tag_list, "event array is stored");

  // Different content / length fails the guard and returns the same ref.
  const changed = applyR1WireEdgeEvent(startedBoard, { kind: "retagged", tags: ["a", "c"] });
  assert.equal(changed, startedBoard);
  assert.deepEqual(changed.tag_list, ["a", "b"]);

  const shorter = applyR1WireEdgeEvent(startedBoard, { kind: "retagged", tags: ["a"] });
  assert.equal(shorter, startedBoard);

  // Fresh board has tag_list === null; an empty event list is NOT equal to
  // SQL/Rust null semantics.
  const fresh = defaultWireBoard();
  const emptyRetag = applyR1WireEdgeEvent(fresh, { kind: "retagged", tags: [] });
  assert.equal(emptyRetag, fresh, "[] must not match state.tag_list = null");
  assert.equal(emptyRetag.tag_list, null);
});

test("noteSeen compares the ?? null-normalized optional note with state.ev", () => {
  const withNote = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "workStarted",
    taskId: 5,
    workLabel: "Work",
    altLabel: "a",
    note: "old-ev",
    tags: [],
  });
  assert.equal(withNote.ev, "old-ev");

  const seen = applyR1WireEdgeEvent(withNote, { kind: "noteSeen", note: "old-ev" });
  assert.notEqual(seen, withNote, "matching note fires the fold");
  assert.equal(seen.ev, "old-ev");

  const other = applyR1WireEdgeEvent(withNote, { kind: "noteSeen", note: "new" });
  assert.equal(other, withNote, "mismatched note is guarded out");

  const absent = applyR1WireEdgeEvent(withNote, { kind: "noteSeen" });
  assert.equal(absent, withNote, "absent note normalizes to null, not 'old-ev'");

  // On a fresh board ev is null; an absent note normalizes to null and the
  // null == null comparison is safe (no null-deref style shortcut).
  const fresh = defaultWireBoard();
  const nullSeen = applyR1WireEdgeEvent(fresh, { kind: "noteSeen" });
  assert.notEqual(nullSeen, fresh);
  assert.equal(nullSeen.ev, null);
});

test("relabel reads the prev snapshot and clearLabel fires only on null label", () => {
  // Sequence 1: fresh board has ev = null; relabel copies prev.ev (null)
  // into label and stores the new label in ev; clearLabel then sees
  // label === null and applies its two constant assignments.
  let board: WireBoard = defaultWireBoard();
  board = applyR1WireEdgeEvent(board, { kind: "relabel", newLabel: "new" });
  assert.equal(board.label, null, "label receives the previous ev snapshot");
  assert.equal(board.ev, "new");
  assert.equal(board.p_count, 0, "relabel does not touch p_count");
  assert.equal(board.order, 0);

  const cleared = applyR1WireEdgeEvent(board, { kind: "clearLabel" });
  assert.notEqual(cleared, board);
  assert.equal(cleared.p_count, 99);
  assert.equal(cleared.order, 7);
  assert.equal(cleared.label, null, "clearLabel assignments do not touch label");
  assert.equal(cleared.ev, "new");

  // Sequence 2: after workStarted with taskId 1 the label is a concrete
  // string and p_count/order were set to 1; clearLabel's guard fails and
  // the state is returned unchanged.
  let worked = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "workStarted",
    taskId: 1,
    workLabel: "L",
    altLabel: null,
    tags: [],
  });
  assert.equal(worked.label, "L");
  assert.equal(worked.p_count, 1);
  assert.equal(worked.order, 1);
  const blockedClear = applyR1WireEdgeEvent(worked, { kind: "clearLabel" });
  assert.equal(blockedClear, worked, "clearLabel guard `state.label == null` fails");
  assert.equal(blockedClear.p_count, 1);
  assert.equal(blockedClear.order, 1);

  // Sequence 3: a board whose ev holds "old-ev" lets relabel move that
  // snapshot into label; clearLabel is then blocked because label is the
  // non-null string "old-ev".
  let noted = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "workStarted",
    taskId: 5,
    workLabel: "Work",
    altLabel: "a",
    note: "old-ev",
    tags: [],
  });
  noted = applyR1WireEdgeEvent(noted, { kind: "relabel", newLabel: "new-label" });
  assert.equal(noted.label, "old-ev", "simultaneous assignment uses prev.ev");
  assert.equal(noted.ev, "new-label");
  const blockedBySnapshot = applyR1WireEdgeEvent(noted, { kind: "clearLabel" });
  assert.equal(blockedBySnapshot, noted);
  assert.equal(blockedBySnapshot.p_count, 5, "workStarted taskId column untouched");
  assert.equal(blockedBySnapshot.order, 5);
});
