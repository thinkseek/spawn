import assert from "node:assert/strict";
import { test } from "node:test";

import {
  applyR1WireEdgeEvent,
  defaultWireBoard,
  isR1WireEdgeEvent,
  parseR1WireEdgeEventJson,
  type R1WireEdgeEvent,
} from "../src/generated/folds/r1_wire_edge.ts";

// R6 Codex R5 P1 #2: the TypeScript boundary must capture each number's
// exact RFC 8259 token and run the same decimal proof as the Rust
// `dsl_r6_exact_int` / SQL numeric checker before producing a JS number.

const BAD_TOKENS = [
  "1.00000000000000001", // 17 fractional digits: non-integral exact value
  "9007199254740992.0", // 2^53: one past the maximum safe integer
  "1e10000", // exponent far beyond the 16-digit scale budget
  "1e-10000", // negative exponent => fractional exact value
] as const;

const GOOD_TOKENS: ReadonlyArray<readonly [string, number]> = [
  ["9007199254740991.0", 9_007_199_254_740_991],
  ["-9007199254740991.0", -9_007_199_254_740_991],
  ["100e-2", 1],
  ["1.5e1", 15],
  ["-0.0", 0],
  ["0e999999999", 0],
  ["0e0", 0],
];

function parse(json: string): R1WireEdgeEvent {
  return parseR1WireEdgeEventJson(json);
}

function assertSafeRangeError(fn: () => unknown, token: string, site: string): void {
  assert.throws(
    fn,
    (err: unknown) =>
      err instanceof RangeError && /safe-integer range/.test((err as Error).message),
    `${site}: token ${token} must throw RangeError naming the safe-integer range`,
  );
}

function workStartedJson(taskIdToken: string): string {
  return `{"kind":"workStarted","taskId":${taskIdToken},"workLabel":"w","altLabel":null,"tags":[]}`;
}

function intListJson(maybeCountToken: string, numsToken = "1"): string {
  return `{"kind":"intListProbe","nums":[${numsToken}],"when_ms":1,"maybe_ms":null,"maybe_count":${maybeCountToken},"stamps":[]}`;
}

function nestedJson(gridToken: string, optElemsToken: string): string {
  return `{"kind":"nestedProbe","grid":${gridToken},"opt_elems":${optElemsToken},"phases":[]}`;
}

test("r6 TS scalar Int: exact boundary tokens normalize at workStarted.taskId", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(workStartedJson(token));
    assert.equal(ev.kind, "workStarted");
    if (ev.kind !== "workStarted") throw new Error("narrowing");
    assert.equal(ev.taskId, want, `token ${token} -> ${want}`);
    if (want === 0) {
      // Both -0.0 and the huge zero exponent must yield canonical +0.
      assert.ok(Object.is(ev.taskId, 0), `token ${token} must be +0`);
      assert.ok(!Object.is(ev.taskId, -0), `token ${token} must not be -0`);
    }
  }
});

test("r6 TS scalar Int: four bad tokens throw safe-integer RangeError", () => {
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(() => parse(workStartedJson(token)), token, "scalar Int");
  }
});

test("r6 TS Option<Int>: maybe_count accepts boundary tokens and null", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(intListJson(token));
    assert.equal(ev.kind, "intListProbe");
    if (ev.kind !== "intListProbe") throw new Error("narrowing");
    assert.equal(ev.maybe_count, want, `maybe_count token ${token}`);
  }
  const nullEv = parse(intListJson("null"));
  assert.equal(nullEv.kind, "intListProbe");
  if (nullEv.kind !== "intListProbe") throw new Error("narrowing");
  assert.equal(nullEv.maybe_count, null);
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(() => parse(intListJson(token)), token, "Option<Int>");
  }
});

test("r6 TS List<Int>: nums exact tokens and mixed list", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(intListJson("0", token));
    assert.equal(ev.kind, "intListProbe");
    if (ev.kind !== "intListProbe") throw new Error("narrowing");
    assert.deepEqual(ev.nums, [want], `nums token ${token}`);
  }
  const mixed = parse(
    `{"kind":"intListProbe","nums":[9007199254740991.0,100e-2,1.5e1,-0.0,0e999999999],"when_ms":1,"maybe_ms":null,"maybe_count":0,"stamps":[]}`,
  );
  assert.equal(mixed.kind, "intListProbe");
  if (mixed.kind !== "intListProbe") throw new Error("narrowing");
  assert.deepEqual(mixed.nums, [9_007_199_254_740_991, 1, 15, 0, 0]);
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(() => parse(intListJson("0", token)), token, "List<Int>");
  }
});

test("r6 TS List<Option<Int>>: opt_elems exact tokens, null elements, bad rejects", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(nestedJson("[]", `[${token}]`));
    assert.equal(ev.kind, "nestedProbe");
    if (ev.kind !== "nestedProbe") throw new Error("narrowing");
    assert.deepEqual(ev.opt_elems, [want], `opt_elems token ${token}`);
  }
  const mixed = parse(nestedJson("[]", "[null,-0.0,100e-2]"));
  assert.equal(mixed.kind, "nestedProbe");
  if (mixed.kind !== "nestedProbe") throw new Error("narrowing");
  assert.deepEqual(mixed.opt_elems, [null, 0, 1]);
  assert.ok(Object.is(mixed.opt_elems[1], 0));
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(() => parse(nestedJson("[]", `[${token}]`)), token, "List<Option<Int>>");
  }
});

test("r6 TS List<List<Int>>: grid exact tokens at depth two", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(nestedJson(`[[${token}]]`, "[]"));
    assert.equal(ev.kind, "nestedProbe");
    if (ev.kind !== "nestedProbe") throw new Error("narrowing");
    assert.deepEqual(ev.grid, [[want]], `grid token ${token}`);
  }
  const deep = parse(nestedJson("[[100e-2,1.5e1],[-0.0,0e0]]", "[]"));
  assert.equal(deep.kind, "nestedProbe");
  if (deep.kind !== "nestedProbe") throw new Error("narrowing");
  assert.deepEqual(deep.grid, [
    [1, 15],
    [0, 0],
  ]);
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(() => parse(nestedJson(`[[${token}]]`, "[]")), token, "List<List<Int>>");
  }
});

test("r6 TS Option<List<Int>>: maybe_nums tokens and explicit null", () => {
  for (const [token, want] of GOOD_TOKENS) {
    const ev = parse(`{"kind":"optListProbe","maybe_nums":[${token}]}`);
    assert.equal(ev.kind, "optListProbe");
    if (ev.kind !== "optListProbe") throw new Error("narrowing");
    assert.deepEqual(ev.maybe_nums, [want], `maybe_nums token ${token}`);
  }
  const nullEv = parse(`{"kind":"optListProbe","maybe_nums":null}`);
  assert.equal(nullEv.kind, "optListProbe");
  if (nullEv.kind !== "optListProbe") throw new Error("narrowing");
  assert.equal(nullEv.maybe_nums, null);
  for (const token of BAD_TOKENS) {
    assertSafeRangeError(
      () => parse(`{"kind":"optListProbe","maybe_nums":[${token}]}`),
      token,
      "Option<List<Int>>",
    );
  }
});

test("r6 TS root arrays are rejected by both is*Event and parse*EventJson", () => {
  const arrayRoots = ['["clearLabel"]', '["unfoldedProbe",1,[],null]'];
  for (const json of arrayRoots) {
    const parsed = JSON.parse(json) as unknown;
    assert.equal(
      isR1WireEdgeEvent(parsed),
      false,
      `isR1WireEdgeEvent must reject array root ${json}`,
    );
    assert.throws(
      () => parse(json),
      (err: unknown) =>
        err instanceof SyntaxError && /root must be a plain object/.test((err as Error).message),
      `parse must reject array root ${json}`,
    );
  }
  // The exact Codex P1 #2 bypass: an array masquerading as the clearLabel
  // event via Object.assign must fail the structural guard.
  const assigned = Object.assign([], { kind: "clearLabel" });
  assert.equal(isR1WireEdgeEvent(assigned), false);
  // The unit event itself still parses through the strict parser.
  const unit = parse(`{"kind":"clearLabel"}`);
  assert.deepEqual(unit, { kind: "clearLabel" });
});

test("r6 TS parser rejects malformed JSON strictly", () => {
  const malformed = [
    "{",
    '{"kind":',
    '{"kind":"x",}',
    '{"kind":"x" "y":1}',
    '{"kind":"workStarted","taskId":1e}',
    '{"kind":"workStarted","taskId":01}',
    '{"kind":"workStarted","taskId":1.}',
    '{"kind":"workStarted","taskId":+1}',
    "123",
    '"a string"',
    "null",
    "true",
    '{"kind":"workStarted","taskId":1} trailing',
  ];
  for (const json of malformed) {
    assert.throws(() => parse(json), SyntaxError, `malformed JSON must throw SyntaxError: ${json}`);
  }
});

test("r6 TS duplicate keys resolve to the last exact token", () => {
  const dupKind = parse(
    `{"kind":"workStarted","kind":"retagged","tags":[]}`,
  );
  assert.equal(dupKind.kind, "retagged");
  const dupTask = parse(
    `{"kind":"workStarted","taskId":1,"taskId":9007199254740991.0,"workLabel":"w","altLabel":null,"tags":[]}`,
  );
  assert.equal(dupTask.kind, "workStarted");
  if (dupTask.kind !== "workStarted") throw new Error("narrowing");
  assert.equal(dupTask.taskId, 9_007_199_254_740_991);
});

test("r6 TS missing required fields throw the pinned diagnostics", () => {
  const cases: ReadonlyArray<readonly [string, string]> = [
    [`{"kind":"workStarted","taskId":1,"workLabel":"w","tags":[]}`, "altLabel"],
    [`{"kind":"optListProbe"}`, "maybe_nums"],
    [`{"kind":"unfoldedProbe","task_id":1,"grid":[]}`, "maybe"],
    [`{"kind":"keywordProbe","gen":"g"}`, "self"],
    [`{"kind":"workStarted","workLabel":"w","altLabel":null,"tags":[]}`, "taskId"],
  ];
  for (const [json, field] of cases) {
    assert.throws(
      () => parse(json),
      (err: unknown) =>
        err instanceof SyntaxError && (err as Error).message.includes(`missing field \`${field}\``),
      `missing ${field} must be diagnosed`,
    );
  }
});

test("r6 TS dslCanonInt normalizes a literal -0 reducer input to +0", () => {
  // The JSON parser already canonicalizes -0.0 tokens; this drives the
  // generated reducer wrapper directly with a JS negative zero to prove the
  // apply-time `n === 0 ? 0 : n` normalization.
  const board = defaultWireBoard();
  const event = {
    kind: "workStarted",
    taskId: -0,
    workLabel: "w",
    altLabel: null,
    tags: [],
  } satisfies R1WireEdgeEvent;
  const next = applyR1WireEdgeEvent(board, event);
  for (const key of ["count", "p_count", "order", "ev_collision_probe", "taskIdMirror"] as const) {
    assert.ok(Object.is(next[key], 0), `state.${key} must be canonical +0`);
    assert.ok(!Object.is(next[key], -0), `state.${key} must not carry -0`);
  }
});

test("r6 TS is*Event accepts a well-formed boundary payload object", () => {
  const good = {
    kind: "workStarted",
    taskId: 9_007_199_254_740_991,
    workLabel: "w",
    altLabel: null,
    tags: ["a"],
  };
  assert.equal(isR1WireEdgeEvent(good), true);
  // The structural guard still enforces the declared field types.
  assert.equal(
    isR1WireEdgeEvent({ kind: "workStarted", taskId: "not-an-int", workLabel: "w", altLabel: null, tags: [] }),
    false,
  );
});
