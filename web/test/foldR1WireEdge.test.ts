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
const DOLLAR_PROBE_LITERAL =
  "@@SPAWN_DSL_DOLLAR_TAG@@ | $dsl_0$ | $dsl_1$ | $spawn_dsl_0$";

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
    // R3 F6/F10 variants: the `prev` field name, every numeric shape, and
    // the required Option<List<Int>> presence contract.
    { kind: "prevProbe", prev: "p", taskId: 7 },
    {
      kind: "intListProbe",
      nums: [1, 2],
      when_ms: 1_780_000_000_000,
      maybe_ms: null,
      maybe_count: -5,
      maybe_extra: 42,
      stamps: [10],
    },
    {
      kind: "intListProbe",
      nums: [],
      when_ms: 0,
      maybe_ms: null,
      maybe_count: null,
      stamps: [],
    },
    { kind: "optListProbe", maybe_nums: [1, 2, 3] },
    { kind: "optListProbe", maybe_nums: null },
    // R4 F3/F4/F7/F8: fold-less probes still get unconditional recursive
    // validation; `self`/`gen` are ordinary raw JSON keys on the TS side.
    { kind: "keywordProbe", self: 7, gen: "x" },
    { kind: "keywordProbe", self: Number.MAX_SAFE_INTEGER, gen: "" },
    {
      kind: "nestedProbe",
      grid: [
        [1, 2],
        [3],
      ],
      opt_elems: [1, null, 2],
      phases: ["idle", "working", "done"],
    },
    { kind: "nestedProbe", grid: [], opt_elems: [], phases: [] },
    {
      kind: "unfoldedProbe",
      task_id: Number.MAX_SAFE_INTEGER,
      grid: [[Number.MIN_SAFE_INTEGER]],
      maybe: null,
    },
    { kind: "unfoldedProbe", task_id: 1, grid: [], maybe: 42 },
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
    dollar_probe: DOLLAR_PROBE_LITERAL,
    taskIdMirror: 0,
    optional_str: null,
    required_str: "base",
    prev_echo: "",
    last_ms: 0,
    num_list: null,
    stamp_list: null,
    maybe_ms_state: null,
    opt_count: null,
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
    dollar_probe: DOLLAR_PROBE_LITERAL,
    taskIdMirror: 0,
    optional_str: null,
    required_str: "base",
    prev_echo: "",
    last_ms: 0,
    num_list: null,
    stamp_list: null,
    maybe_ms_state: null,
    opt_count: null,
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

test("r1_wire_edge dollar_probe default preserves the raw F9 literal verbatim", () => {
  assert.equal(defaultWireBoard().dollar_probe, DOLLAR_PROBE_LITERAL);
});

test("r1_wire_edge prevProbe keeps the event `prev` binding and snapshot ordering", () => {
  // TS apply is immutable: the fold builds the next state from the OLD state,
  // so prev_echo captures the pre-assignment required_str exactly like the
  // Rust `_dsl_prev` snapshot and the SQL `_p11` copy.
  const fresh = defaultWireBoard();
  const blocked = applyR1WireEdgeEvent(fresh, {
    kind: "prevProbe",
    prev: "new-prev",
    taskId: 7,
  });
  assert.equal(blocked, fresh, "optional_str=null != required_str='base' → guard out");
  assert.equal(blocked.required_str, "base");
  assert.equal(blocked.prev_echo, "");
  assert.equal(blocked.taskIdMirror, 0);

  const aligned: WireBoard = { ...fresh, optional_str: "base" };
  const fired = applyR1WireEdgeEvent(aligned, {
    kind: "prevProbe",
    prev: "new-prev",
    taskId: 7,
  });
  assert.notEqual(fired, aligned);
  assert.equal(fired.prev_echo, "base", "prev_echo captures the old required_str");
  assert.equal(fired.required_str, "new-prev");
  assert.equal(fired.taskIdMirror, 7);
  assert.equal(fired.optional_str, "base", "the fold never rewrites optional_str");

  // Guard is now false (optional_str "base" !== required_str "new-prev").
  const replayed = applyR1WireEdgeEvent(fired, {
    kind: "prevProbe",
    prev: "again",
    taskId: 8,
  });
  assert.equal(replayed, fired);
  assert.equal(replayed.prev_echo, "base");
  assert.equal(replayed.required_str, "new-prev");
  assert.equal(replayed.taskIdMirror, 7);

  // Re-align to the new required_str; the next snapshot carries "new-prev".
  const realigned: WireBoard = { ...fired, optional_str: "new-prev" };
  const third = applyR1WireEdgeEvent(realigned, {
    kind: "prevProbe",
    prev: "third",
    taskId: 9,
  });
  assert.equal(third.prev_echo, "new-prev");
  assert.equal(third.required_str, "third");
  assert.equal(third.taskIdMirror, 9);
});

test("r1_wire_edge intListProbe enforces the safe-integer domain at every shape", () => {
  const B = Number.MAX_SAFE_INTEGER;
  const NB = Number.MIN_SAFE_INTEGER;
  const boundary = {
    kind: "intListProbe" as const,
    nums: [B, NB],
    when_ms: B,
    maybe_ms: null as number | null,
    maybe_count: NB,
    maybe_extra: B,
    stamps: [B],
  };
  assert.equal(isR1WireEdgeEvent(boundary), true, "both boundaries accepted");
  assert.equal(
    isR1WireEdgeEvent({ ...boundary, maybe_extra: undefined }),
    true,
    "optional numeric field may be absent",
  );

  const tooBig = B + 1;
  assert.equal(isR1WireEdgeEvent({ ...boundary, when_ms: tooBig }), false, "scalar upper");
  assert.equal(isR1WireEdgeEvent({ ...boundary, nums: [1, tooBig] }), false, "list element upper");
  assert.equal(isR1WireEdgeEvent({ ...boundary, stamps: [tooBig] }), false, "timestamp list upper");
  assert.equal(isR1WireEdgeEvent({ ...boundary, maybe_ms: tooBig }), false, "Option scalar upper");
  assert.equal(
    isR1WireEdgeEvent({ ...boundary, maybe_count: NB - 1 }),
    false,
    "Option scalar lower",
  );
  assert.equal(
    isR1WireEdgeEvent({ ...boundary, maybe_extra: -tooBig }),
    false,
    "optional numeric lower",
  );
  assert.equal(isR1WireEdgeEvent({ ...boundary, nums: [1.5] }), false, "float list element");
  assert.equal(isR1WireEdgeEvent({ ...boundary, stamps: [Number.NaN] }), false, "NaN list element");
  assert.equal(isR1WireEdgeEvent({ ...boundary, when_ms: "1" }), false, "numeric string");

  // Required explicit Option keys must be present even when null.
  const missingMaybeMs = { ...boundary };
  delete (missingMaybeMs as Record<string, unknown>).maybe_ms;
  assert.equal(isR1WireEdgeEvent(missingMaybeMs), false, "missing maybe_ms rejected");
  const missingMaybeCount = { ...boundary };
  delete (missingMaybeCount as Record<string, unknown>).maybe_count;
  assert.equal(isR1WireEdgeEvent(missingMaybeCount), false, "missing maybe_count rejected");
});

test("r1_wire_edge intListProbe apply mirrors every numeric state field", () => {
  const board = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "intListProbe",
    nums: [1, 2, 3],
    when_ms: 1_780_000_000_000,
    maybe_ms: 123,
    maybe_count: -5,
    maybe_extra: 42,
    stamps: [10, 20],
  });
  assert.equal(board.last_ms, 1_780_000_000_000);
  assert.equal(board.maybe_ms_state, 123);
  assert.equal(board.opt_count, -5);
  assert.deepEqual(board.stamp_list, [10, 20]);
  assert.deepEqual(board.num_list, [1, 2, 3]);

  const cleared = applyR1WireEdgeEvent(board, {
    kind: "intListProbe",
    nums: [],
    when_ms: 0,
    maybe_ms: null,
    maybe_count: null,
    stamps: [],
  });
  assert.equal(cleared.maybe_ms_state, null);
  assert.equal(cleared.opt_count, null);
  assert.deepEqual(cleared.stamp_list, []);
  assert.deepEqual(cleared.num_list, []);
});

test("r1_wire_edge optListProbe enforces key presence and safe list elements", () => {
  assert.equal(isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: [1, 2, 3] }), true);
  assert.equal(isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: null }), true);
  assert.equal(isR1WireEdgeEvent({ kind: "optListProbe" }), false, "missing key rejected");
  assert.equal(
    isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: undefined }),
    false,
    "explicit undefined rejected for required Option key",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: [Number.MAX_SAFE_INTEGER + 1] }),
    false,
    "unsafe list element rejected",
  );
  assert.equal(isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: ["x"] }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "optListProbe", maybe_nums: {} }), false);

  let board = applyR1WireEdgeEvent(defaultWireBoard(), {
    kind: "optListProbe",
    maybe_nums: [7, 8, 9],
  });
  assert.deepEqual(board.num_list, [7, 8, 9]);
  board = applyR1WireEdgeEvent(board, { kind: "optListProbe", maybe_nums: null });
  assert.equal(board.num_list, null);
});

test("r1_wire_edge R4 keyword/nested/unfolded probes validate recursively without folds", () => {
  // keywordProbe (R4 F7): the special Rust keyword mapping is codegen-only;
  // the wire contract keeps the raw spellings `self` and `gen`.
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe", self: 7, gen: "x" }), true);
  assert.equal(
    isR1WireEdgeEvent({ kind: "keywordProbe", self: Number.MAX_SAFE_INTEGER, gen: "x" }),
    true,
    "upper safe boundary accepted",
  );
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe", self: 1.5, gen: "x" }), false, "float self");
  assert.equal(
    isR1WireEdgeEvent({ kind: "keywordProbe", self: Number.MAX_SAFE_INTEGER + 1, gen: "x" }),
    false,
    "over-bound self",
  );
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe", self: "7", gen: "x" }), false, "numeric string self");
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe", self: 7, gen: 9 }), false, "non-string gen");
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe", self: 7 }), false, "missing gen");
  assert.equal(isR1WireEdgeEvent({ kind: "keywordProbe" }), false, "missing both fields");

  // nestedProbe (R4 F4): recursive List<List<Int>>, List<Option<Int>> and
  // List<WirePhase> validation mirrors the SQL dsl_chk_t10/t11/t13 chain and
  // the Rust dsl_check_t10/t11/t13 wrappers.
  assert.equal(
    isR1WireEdgeEvent({
      kind: "nestedProbe",
      grid: [
        [1, 2],
        [3],
      ],
      opt_elems: [1, null, 2],
      phases: ["idle", "working", "done"],
    }),
    true,
    "full recursive shape accepted",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [[1, Number.MAX_SAFE_INTEGER + 1]], opt_elems: [], phases: [] }),
    false,
    "nested grid element over safe bound",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [[1.5]], opt_elems: [], phases: [] }),
    false,
    "nested grid float",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: 5, opt_elems: [], phases: [] }),
    false,
    "grid not an array",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [1], opt_elems: [], phases: [] }),
    false,
    "grid outer elements must themselves be arrays",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [[null]], opt_elems: [], phases: [] }),
    false,
    "plain List<Int> rejects null inner elements",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [], opt_elems: [1.5], phases: [] }),
    false,
    "List<Option<Int>> float element",
  );
  assert.equal(
    isR1WireEdgeEvent({
      kind: "nestedProbe",
      grid: [],
      opt_elems: [Number.MAX_SAFE_INTEGER + 1],
      phases: [],
    }),
    false,
    "List<Option<Int>> over-bound element",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [], opt_elems: ["x"], phases: [] }),
    false,
    "List<Option<Int>> string element",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [], opt_elems: [], phases: ["bogus"] }),
    false,
    "unknown enum phase label",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "nestedProbe", grid: [], opt_elems: [], phases: "idle" }),
    false,
    "phases must be an array",
  );

  // unfoldedProbe (R4 F3): declared with NO fold rule; validation is still
  // unconditional, and the required explicit Option `maybe` keeps the
  // hasOwnProperty presence contract.
  assert.equal(
    isR1WireEdgeEvent({
      kind: "unfoldedProbe",
      task_id: Number.MAX_SAFE_INTEGER,
      grid: [[Number.MIN_SAFE_INTEGER]],
      maybe: null,
    }),
    true,
    "boundary values accepted on a fold-less event",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: Number.MAX_SAFE_INTEGER + 1, grid: [], maybe: null }),
    false,
    "task_id over bound without any fold",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: 1, grid: [[1.5]], maybe: null }),
    false,
    "nested grid float on fold-less event",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: 1, grid: [], maybe: 42 }),
    true,
    "maybe accepts a concrete number",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: 1, grid: [] }),
    false,
    "missing required explicit Option `maybe` key",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: 1, grid: [], maybe: undefined }),
    false,
    "explicit undefined for required Option key",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "unfoldedProbe", task_id: 1, grid: [], maybe: "x" }),
    false,
    "maybe must be number or null",
  );

  // The generated apply switch has no arm for these variants and falls through
  // to `default: return state`; a valid event therefore preserves the board
  // reference (validation already ran at the boundary, matching the Rust
  // wildcard apply and the SQL branch that only validates).
  const board = defaultWireBoard();
  for (const ev of [
    { kind: "keywordProbe", self: 1, gen: "g" } as R1WireEdgeEvent,
    { kind: "nestedProbe", grid: [], opt_elems: [], phases: [] } as R1WireEdgeEvent,
    { kind: "unfoldedProbe", task_id: 1, grid: [], maybe: null } as R1WireEdgeEvent,
  ]) {
    assert.equal(applyR1WireEdgeEvent(board, ev), board, `${ev.kind} has no fold rule`);
  }
});

test("r1_wire_edge R5 integral float tokens decode across recursive TS shapes", () => {
  // R5 F4 parity: raw JSON spellings `1.0` and `1e2` are integral numbers
  // after JSON.parse (JS has no int/float split); the shared safe-integer
  // predicate (Number.isInteger && Number.isSafeInteger) must accept them at
  // every nesting depth, mirroring the Rust f64-aware visitor and the SQL
  // numeric-first CASE.
  const parse = (raw: string): unknown => JSON.parse(raw);

  const workFloat = parse(
    '{"kind":"workStarted","taskId":1.0,"workLabel":"w","altLabel":null,"tags":[]}',
  );
  assert.equal(isR1WireEdgeEvent(workFloat), true, "taskId 1.0 accepted");
  const board1 = applyR1WireEdgeEvent(defaultWireBoard(), workFloat as R1WireEdgeEvent);
  assert.equal(board1.count, 1);
  assert.equal(board1.p_count, 1);
  assert.equal(board1.order, 1);
  assert.equal(board1.ev_collision_probe, 1);
  assert.equal(board1.phase, "working");
  assert.equal(board1.label, "w");

  const workExp = parse(
    '{"kind":"workStarted","taskId":1e2,"workLabel":"w","altLabel":null,"tags":[]}',
  );
  assert.equal(isR1WireEdgeEvent(workExp), true, "taskId 1e2 accepted");
  const board2 = applyR1WireEdgeEvent(defaultWireBoard(), workExp as R1WireEdgeEvent);
  assert.equal(board2.count, 100);
  assert.equal(board2.p_count, 100);
  assert.equal(board2.order, 100);

  // Recursive shapes carry the float tokens at leaf depth.
  const nestedFloat = parse(
    '{"kind":"nestedProbe","grid":[[1.0],[2e0]],"opt_elems":[1.0,null,2e0],"phases":[]}',
  );
  assert.equal(isR1WireEdgeEvent(nestedFloat), true, "integral floats through grid/opt_elems");
  const nestedRec = nestedFloat as { grid: number[][]; opt_elems: (number | null)[] };
  assert.deepEqual(nestedRec.grid, [[1], [2]]);
  assert.deepEqual(nestedRec.opt_elems, [1, null, 2]);

  const unfoldedFloat = parse(
    '{"kind":"unfoldedProbe","task_id":1.0,"grid":[],"maybe":null}',
  );
  assert.equal(isR1WireEdgeEvent(unfoldedFloat), true, "unfolded task_id 1.0 accepted");

  const intsFloat = parse(
    '{"kind":"intListProbe","nums":[1.0,2e0],"when_ms":100.0,"maybe_ms":2e3,"maybe_count":3.0,"maybe_extra":4e0,"stamps":[5.0,6e1]}',
  );
  assert.equal(isR1WireEdgeEvent(intsFloat), true, "float tokens on every integer shape");
  const intsBoard = applyR1WireEdgeEvent(defaultWireBoard(), intsFloat as R1WireEdgeEvent);
  assert.deepEqual(intsBoard.num_list, [1, 2]);
  assert.equal(intsBoard.last_ms, 100);
  assert.equal(intsBoard.maybe_ms_state, 2000);
  assert.equal(intsBoard.opt_count, 3);
  assert.deepEqual(intsBoard.stamp_list, [5, 60]);

  // Negative raw tokens: fractional, over-2^53 float spelling, wrong types.
  const badRaw: Array<[string, string]> = [
    ["taskId fractional", '{"kind":"workStarted","taskId":1.5,"workLabel":"w","altLabel":null,"tags":[]}'],
    ["taskId 2^53 float", '{"kind":"workStarted","taskId":9007199254740992.0,"workLabel":"w","altLabel":null,"tags":[]}'],
    ["taskId string", '{"kind":"workStarted","taskId":"1","workLabel":"w","altLabel":null,"tags":[]}'],
    ["taskId bool", '{"kind":"workStarted","taskId":true,"workLabel":"w","altLabel":null,"tags":[]}'],
    ["grid fractional", '{"kind":"nestedProbe","grid":[[1.5]],"opt_elems":[],"phases":[]}'],
    ["grid 2^53 float", '{"kind":"nestedProbe","grid":[[9007199254740992.0]],"opt_elems":[],"phases":[]}'],
    ["opt_elems fractional", '{"kind":"nestedProbe","grid":[],"opt_elems":[1.5],"phases":[]}'],
    ["opt_elems 2^53 float", '{"kind":"nestedProbe","grid":[],"opt_elems":[9007199254740992.0],"phases":[]}'],
    ["nums fractional", '{"kind":"intListProbe","nums":[1.5],"when_ms":0,"maybe_ms":null,"maybe_count":null,"stamps":[]}'],
    ["maybe_count string", '{"kind":"intListProbe","nums":[],"when_ms":0,"maybe_ms":null,"maybe_count":"3","stamps":[]}'],
  ];
  for (const [label, raw] of badRaw) {
    assert.equal(isR1WireEdgeEvent(parse(raw)), false, `${label} rejected`);
  }

  // NaN/Infinity are not valid JSON tokens: JSON.parse itself must reject
  // them, and direct in-memory values fail the safe-integer predicate too.
  for (const token of ["NaN", "Infinity", "-Infinity"]) {
    assert.throws(
      () => JSON.parse(`{"kind":"workStarted","taskId":${token},"workLabel":"w","altLabel":null,"tags":[]}`),
      SyntaxError,
      `raw ${token} is not JSON`,
    );
  }
  assert.equal(
    isR1WireEdgeEvent({ kind: "workStarted", taskId: Number.NaN, workLabel: "w", altLabel: null, tags: [] }),
    false,
    "NaN value rejected",
  );
  assert.equal(
    isR1WireEdgeEvent({ kind: "workStarted", taskId: Number.POSITIVE_INFINITY, workLabel: "w", altLabel: null, tags: [] }),
    false,
    "Infinity value rejected",
  );
});
