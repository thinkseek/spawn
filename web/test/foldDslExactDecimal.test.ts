import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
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
//
// R7 Codex R6 closures added below:
//  P1#1 PG17 numeric admission predicate is the FIRST stage on every number
//       token (whole-document scan, including ignored/nested values);
//  P1#2 whole-wire string hygiene (paired surrogates, NUL, key scan);
//  P1#4 generator name-allocation collisions proven via CLI + strict tsc;
//  P1#5 conditional exact-int kit on a no-Int Heartbeat spec;
//  P1#6 computed `__proto__` keys on every emitted literal/read;
//  P2a  type-directed -0 canon wraps through Option/List;
//  P2b  128-deep JSON nesting guard.
//
// R8 final-fix closures added below:
//  P1#1 the stale TS exponent clamp at 1_000_000 is deleted; the PG-first
//       predicate already caps the exponent at 1_073_741_823 (an exact JS
//       safe integer), so `0.<999999 zeros>1e1000001` normalizes to 10;
//  P1#2 the strict text parser runs wireStringOk on every DECODED string at
//       the shared string-return chokepoint, rejecting LITERAL lone surrogates
//       in values, object keys and ignored nested strings (paired pairs pass);
//  P2   wireDocOk gains a depth cap (128) and an ancestor Set with
//       try/finally deletion: cyclic in-memory docs return false, 129-deep
//       chains return false cleanly, shared non-cyclic DAG refs stay true.
//
// R9 final-fix closures added below:
//  P1   every generated TS intrinsic `Set` reference is qualified through
//       `globalThis.Set`, so a spec declaring `state Set` / `enum Set` (a
//       module-local type binding named `Set`) cannot shadow the generic and
//       trigger TS2315 under strict standalone tsc; a synthetic `Demo` spec
//       with `state Set` is compiled and proof-checked.
//  P2   `wireDocOk` counts the root event object as container depth 1,
//       exactly like the strict text parser (`depth += 1` per container,
//       reject `depth > 128`): a root event plus 127 nested arrays (128
//       total containers) passes BOTH `parse*EventJson` and `is*Event`, while
//       root plus 128 nested arrays (129 total, innermost empty) is rejected
//       by BOTH.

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

// ───────────────────────────────────────────────────────────────────────────
// R7 Codex R6 closures (PR #449 R7)
// ───────────────────────────────────────────────────────────────────────────

const WEB_TEST_DIR = dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = join(WEB_TEST_DIR, "..", "..");

function assertPgLimitError(fn: () => unknown, token: string, suffix: RegExp): void {
  assert.throws(
    fn,
    (err: unknown) =>
      err instanceof SyntaxError &&
      /exceeds the PostgreSQL numeric limits/.test((err as Error).message) &&
      suffix.test((err as Error).message),
    `token ${token} must fail the PG17 numeric admission predicate with ${suffix}`,
  );
}

test("r7 TS P1#1 PG17 numeric limits reject out-of-range tokens with shared suffixes", () => {
  assertPgLimitError(() => parse(workStartedJson("0e-16384")), "0e-16384", /\(scale\)/);
  assertPgLimitError(() => parse(workStartedJson("0.0e-16383")), "0.0e-16383", /\(scale\)/);
  assertPgLimitError(() => parse(workStartedJson("1e131072")), "1e131072", /\(weight\)/);

  // Million-digit significand with a huge negative exponent: the saturating
  // exponent accumulator keeps this linear; the scale gate rejects it.
  const big1m = `1${"0".repeat(1_000_000)}e-1000001`;
  assertPgLimitError(() => parse(workStartedJson(big1m)), "big1m", /PostgreSQL numeric limits/);

  // Million-digit exponent magnitude with nonzero digits trips the
  // saturated exponent cap (suffix `(exponent)`).
  const bigExp = `1e${"1".repeat(1_000_000)}`;
  assertPgLimitError(() => parse(workStartedJson(bigExp)), "bigExp", /\(exponent\)/);
});

test("r7 TS P1#1 PG boundary zero is accepted; PG-admissible tokens still reach safe-int", () => {
  const boundary = parse(workStartedJson("0e-16383"));
  assert.equal(boundary.kind, "workStarted");
  if (boundary.kind !== "workStarted") throw new Error("narrowing");
  assert.equal(boundary.taskId, 0);
  assert.ok(Object.is(boundary.taskId, 0), "0e-16383 must decode to canonical +0");

  // 1e131071 has PG weight 32767 (the admitted maximum) so it passes the
  // PG predicate and must die at the second-stage safe-integer proof.
  assert.throws(
    () => parse(workStartedJson("1e131071")),
    (err: unknown) =>
      err instanceof RangeError &&
      /safe-integer range/.test((err as Error).message) &&
      !/PostgreSQL numeric limits/.test((err as Error).message),
    "1e131071 must reach the safe-integer stage",
  );

  // The four R6 BAD_TOKENS are PG-admissible and remain safe-range failures.
  for (const token of BAD_TOKENS) {
    assert.throws(
      () => parse(workStartedJson(token)),
      (err: unknown) =>
        err instanceof RangeError &&
        /safe-integer range/.test((err as Error).message) &&
        !/PostgreSQL numeric limits/.test((err as Error).message),
      `R6 BAD_TOKEN ${token} must pass PG and fail safe-integer`,
    );
  }
});

test("r7 TS P1#1 PG scan covers ignored and nested number positions", () => {
  // An extreme number in an unknown/ignored field of a fieldless event is
  // still tokenized and PG-checked by the whole-document parser.
  assertPgLimitError(
    () => parse('{"kind":"clearLabel","ignored":0e-16384}'),
    "ignored scale",
    /\(scale\)/,
  );
  // A number inside a List<String> slot is scanned before string decoding.
  assertPgLimitError(
    () => parse('{"kind":"workStarted","taskId":1,"workLabel":"w","altLabel":null,"tags":["x",1e-16384]}'),
    "tags number",
    /\(scale\)/,
  );
  // Extreme weight inside a nested unknown object value.
  assertPgLimitError(
    () => parse('{"kind":"clearLabel","nested":{"x":1e131072}}'),
    "nested weight",
    /\(weight\)/,
  );
});

test("r7 TS P1#2 strict parser rejects lone surrogates and NUL escapes", () => {
  const relabelJson = (rawStringEscape: string): string =>
    `{"kind":"relabel","newLabel":"${rawStringEscape}"}`;
  // The arguments below contain doubled backslashes so the JSON TEXT fed to
  // the parser carries the raw `\uXXXX` escape sequence.
  assert.throws(() => parse(relabelJson("\\ud800")), /unpaired high surrogate/);
  assert.throws(() => parse(relabelJson("\\udc00")), /unpaired low surrogate/);
  assert.throws(() => parse(relabelJson("\\ud83d\\ud800")), /unpaired high surrogate/);
  assert.throws(() => parse(relabelJson("a\\u0000b")), /NUL character/);
  // A literal NUL byte in the JSON text hits the <0x20 control check.
  assert.throws(
    () => parse('{"kind":"relabel","newLabel":"a\0b"}'),
    /control character|NUL/,
  );
  // Escaped NUL in an object key goes through the same string-literal kit.
  assert.throws(() => parse('{"kind":"clearLabel","a\\u0000b":1}'), /NUL character/);

  // A properly paired surrogate (U+1F600 😀) is accepted and decoded.
  const emoji = parse(relabelJson("\\ud83d\\ude00"));
  assert.equal(emoji.kind, "relabel");
  if (emoji.kind !== "relabel") throw new Error("narrowing");
  assert.equal(emoji.newLabel, "😀");
  assert.equal(emoji.newLabel.length, 2);
  assert.equal(emoji.newLabel.charCodeAt(0), 0xd83d);
  assert.equal(emoji.newLabel.charCodeAt(1), 0xde00);
});

test("r7 TS P1#2 is*Event whole-document guard rejects hygiene violations", () => {
  assert.equal(isR1WireEdgeEvent({ kind: "relabel", newLabel: "\ud800" }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "relabel", newLabel: "\udc00" }), false);
  assert.equal(isR1WireEdgeEvent({ kind: "relabel", newLabel: "a\0b" }), false);

  // JSON.parse turns the escapes into actual bad chars in keys/values; the
  // wireDocOk key+value scan must reject them before any kind decoder.
  const nulKeyDoc = JSON.parse('{"kind":"clearLabel","bad\\u0000key":1}') as unknown;
  assert.equal(isR1WireEdgeEvent(nulKeyDoc), false);
  const loneKeyDoc = JSON.parse('{"kind":"clearLabel","bad\\ud800key":1}') as unknown;
  assert.equal(isR1WireEdgeEvent(loneKeyDoc), false);
  const loneValueDoc = JSON.parse('{"kind":"relabel","newLabel":"bad\\ud800value"}') as unknown;
  assert.equal(isR1WireEdgeEvent(loneValueDoc), false);

  // Paired emoji in values and tags passes the guard.
  assert.equal(isR1WireEdgeEvent({ kind: "relabel", newLabel: "😀" }), true);
  assert.equal(
    isR1WireEdgeEvent({
      kind: "workStarted",
      taskId: 1,
      workLabel: "w😀",
      altLabel: null,
      tags: ["t😀"],
    }),
    true,
  );
});

test("r7 TS P2a type-directed -0 canon wraps List<Int> and Option<Int> paths", () => {
  // RAW `-0` token text is required: JSON.stringify({ x: -0 }) serializes
  // as `"0"` and would never reach the -0-preserving decoder/wrap paths.
  const rawIntList =
    '{"kind":"intListProbe","nums":[-0,1],"when_ms":-0,"maybe_ms":-0,' +
    '"maybe_count":-0,"maybe_extra":1,"stamps":[-0]}';

  // Parse-stage exact decoder canonicalizes every integer-family token.
  const parsed = parse(rawIntList);
  assert.equal(parsed.kind, "intListProbe");
  if (parsed.kind !== "intListProbe") throw new Error("narrowing");
  assert.ok(Object.is(parsed.nums[0], 0), "parse nums[0] is canonical +0");
  assert.ok(!Object.is(parsed.nums[0], -0));
  assert.ok(Object.is(parsed.when_ms, 0), "parse when_ms +0");
  assert.ok(Object.is(parsed.maybe_ms, 0), "parse maybe_ms +0");
  assert.ok(Object.is(parsed.maybe_count, 0), "parse maybe_count +0");
  assert.ok(Object.is(parsed.stamps[0], 0), "parse stamps[0] +0");

  // Guard + apply path: JSON.parse preserves JS -0 in the live values, and
  // the emitted type-directed IIFE/.map canon wraps must normalize targets.
  const live = JSON.parse(rawIntList) as unknown;
  assert.equal(isR1WireEdgeEvent(live), true);
  const liveEvent = live as R1WireEdgeEvent;
  if (liveEvent.kind !== "intListProbe") throw new Error("narrowing");
  assert.ok(Object.is(liveEvent.nums[0], -0), "fixture must preserve raw -0");
  const next = applyR1WireEdgeEvent(defaultWireBoard(), liveEvent);
  assert.ok(Object.is(next.num_list?.[0], 0), "state.num_list[0] canonical +0");
  assert.ok(!Object.is(next.num_list?.[0], -0));
  assert.ok(Object.is(next.last_ms, 0), "state.last_ms +0");
  assert.ok(Object.is(next.maybe_ms_state, 0), "state.maybe_ms_state +0");
  assert.ok(Object.is(next.opt_count, 0), "state.opt_count +0");
  assert.ok(Object.is(next.stamp_list?.[0], 0), "state.stamp_list[0] +0");

  // Option<List<Int>> probe: raw -0 inside maybe_nums on both paths.
  const rawOptList = '{"kind":"optListProbe","maybe_nums":[-0]}';
  const optParsed = parse(rawOptList);
  assert.equal(optParsed.kind, "optListProbe");
  if (optParsed.kind !== "optListProbe") throw new Error("narrowing");
  assert.ok(Object.is(optParsed.maybe_nums?.[0], 0), "parse maybe_nums[0] +0");
  const optLive = JSON.parse(rawOptList) as unknown;
  assert.equal(isR1WireEdgeEvent(optLive), true);
  const optNext = applyR1WireEdgeEvent(defaultWireBoard(), optLive as R1WireEdgeEvent);
  assert.ok(Object.is(optNext.num_list?.[0], 0), "optList -> num_list[0] +0");
  assert.ok(!Object.is(optNext.num_list?.[0], -0));

  // Explicit null Options and empty Lists stay null/empty through the wraps.
  const nullOpt = applyR1WireEdgeEvent(defaultWireBoard(), parse(intListJson("null", "")));
  assert.equal(nullOpt.opt_count, null);
  assert.equal(nullOpt.maybe_ms_state, null);
  assert.deepEqual(nullOpt.num_list, []);
  assert.deepEqual(nullOpt.stamp_list, []);
});

test("r7 TS P2b nesting depth guard rejects more than 128 levels", () => {
  const tooDeep = "[".repeat(5000) + "]".repeat(5000);
  assert.throws(() => parse(tooDeep), /JSON nesting depth exceeded/);
  const depth129 = "[".repeat(129) + "0" + "]".repeat(129);
  assert.throws(() => parse(depth129), /JSON nesting depth exceeded/);
  // Exactly 128 nested arrays pass the depth counter; the event wrapper then
  // rejects the array root (root must be a plain object), not the guard.
  const depth128 = "[".repeat(128) + "0" + "]".repeat(128);
  assert.throws(
    () => parse(depth128),
    (err: unknown) =>
      err instanceof SyntaxError &&
      /root must be a plain object/.test((err as Error).message) &&
      !/JSON nesting depth exceeded/.test((err as Error).message),
    "depth 128 is admitted by the depth counter and fails only as root",
  );
});

// ── R8 final-fix regressions (PR #449 R8) ──────────────────────────────────

test("r8 TS P1#1 giant leading-zero fraction + exponent 1000001 decodes to exact 10", () => {
  // 999,999 fraction zeros followed by the significant `1`, exponent +1000001:
  // fracLen=1,000,000 and exp=1,000,001 give net scale 1, so the canonical
  // integer is 10. The stale `dslE > 1_000_000` clamp rewrote the exponent
  // to 1,000,000 and collapsed the scale to 0 -> wrong value 1.
  const token = "0." + "0".repeat(999_999) + "1e1000001";
  const ev = parse(workStartedJson(token));
  assert.equal(ev.kind, "workStarted");
  if (ev.kind !== "workStarted") throw new Error("narrowing");
  assert.equal(ev.taskId, 10, "exact exponent (PG-capped at 1_073_741_823) must yield 10");
});

test("r8 TS P1#2 literal lone surrogates in strings/keys/nested values throw SyntaxError", () => {
  const loneHigh = String.fromCharCode(0xd800);
  const loneLow = String.fromCharCode(0xdc00);
  const cases: ReadonlyArray<readonly [string, string]> = [
    ["declared string value newLabel (lone high)", `{"kind":"relabel","newLabel":"${loneHigh}"}`],
    ["declared string value newLabel (lone low)", `{"kind":"relabel","newLabel":"${loneLow}"}`],
    ["object key (lone high)", `{"kind":"clearLabel","${loneHigh}":1}`],
    ["object key (lone low)", `{"kind":"clearLabel","${loneLow}":1}`],
    ["ignored nested string value", `{"kind":"clearLabel","ignored":{"note":"${loneHigh}"}}`],
    ["ignored top-level string value", `{"kind":"clearLabel","note":"${loneLow}"}`],
  ];
  for (const [label, json] of cases) {
    assert.throws(
      () => parse(json),
      (err: unknown) =>
        err instanceof SyntaxError && /lone surrogate or NUL/.test((err as Error).message),
      `R8 P1#2 ${label} must be rejected at the decoded-string chokepoint`,
    );
  }

  // A valid literal surrogate pair (the emoji 😀 = U+1F600) still decodes.
  const pair = String.fromCharCode(0xd83d, 0xde00);
  const emoji = parse(`{"kind":"relabel","newLabel":"${pair}"}`);
  assert.equal(emoji.kind, "relabel");
  if (emoji.kind !== "relabel") throw new Error("narrowing");
  assert.equal(emoji.newLabel, "😀");
  assert.equal(emoji.newLabel.length, 2, "the pair stays two UTF-16 code units");
  assert.equal(emoji.newLabel.codePointAt(0), 0x1f600);
});

test("r8 TS P2 wireDocOk rejects cycles and 129-deep chains but allows shared DAG refs", () => {
  // Cyclic object: the ancestor Set detects the back-edge and returns false
  // instead of recursing until a RangeError.
  const cyclic: Record<string, unknown> = { kind: "clearLabel" };
  cyclic.self = cyclic;
  assert.equal(isR1WireEdgeEvent(cyclic), false, "cyclic object -> false");

  const cyclicArray: unknown[] = [];
  cyclicArray.push(cyclicArray);
  assert.equal(
    isR1WireEdgeEvent({ kind: "clearLabel", loop: cyclicArray }),
    false,
    "cyclic array nested under an ignored property -> false",
  );

  // 129 nested arrays under the root event: after the R9 depth alignment the
  // root object counts as depth 1, so the innermost array is entered at
  // depth 130 > 128 and the guard returns false cleanly.
  let deep: unknown = null;
  for (let i = 0; i < 129; i += 1) {
    deep = [deep];
  }
  assert.equal(
    isR1WireEdgeEvent({ kind: "clearLabel", deep }),
    false,
    "129-deep ignored array chain -> false without stack overflow",
  );

  // A shared non-cyclic DAG reference is visited twice; the try/finally delete
  // after the first visit keeps the second visit allowed.
  const shared: Record<string, unknown> = { note: "shared" };
  const dag: Record<string, unknown> = { kind: "clearLabel", a: shared, b: shared };
  assert.equal(isR1WireEdgeEvent(dag), true, "shared non-cyclic DAG ref -> true");
});

// ── R9 final-fix regressions (PR #449 R9) ─────────────────────────────────

/**
 * Build a chain of exactly `n` nested arrays whose INNERMOST array is empty.
 * Array #n is `[]`; array #k (1 <= k < n) is `[array #(k+1)]`. Wrapping the
 * chain as an ignored `deep` field of a root event object therefore yields
 * `n + 1` total containers (root object + n arrays).
 */
function emptyInnermostArrayChain(n: number): unknown[] {
  let node: unknown = [];
  for (let i = 1; i < n; i += 1) {
    node = [node];
  }
  return node as unknown[];
}

test("r9 TS P2 root-counted depth parity: 128 containers pass and 129 empty-inner reject on both paths", () => {
  // The strict text parser counts the root event object as depth 1 (it does
  // `depth += 1` on every `{`/`[` entry and throws when `depth > 128`). The
  // aligned wireDocOk starts `dslDepth = 1` with the same gate. The boundary
  // is pinned with an EMPTY innermost array so no leaf recursion can mask the
  // off-by-one at the container-entry check.
  const boundaryCases: ReadonlyArray<readonly [number, boolean, string]> = [
    [127, true, "root + 127 arrays = 128 containers (max admitted)"],
    [128, false, "root + 128 arrays = 129 containers (over cap, empty inner)"],
  ];
  for (const [nestedArrays, shouldPass, label] of boundaryCases) {
    const doc: Record<string, unknown> = {
      kind: "clearLabel",
      deep: emptyInnermostArrayChain(nestedArrays),
    };
    const json = JSON.stringify(doc);

    // Path 1: the strict text parser `parse*EventJson`.
    if (shouldPass) {
      const ev = parse(json);
      assert.equal(ev.kind, "clearLabel", `parse must admit ${label}`);
    } else {
      assert.throws(
        () => parse(json),
        (err: unknown) =>
          err instanceof SyntaxError &&
          /JSON nesting depth exceeded/.test((err as Error).message),
        `parse must reject ${label}`,
      );
    }

    // Path 2: the structural guard `is*Event` on the equivalent live document
    // (JSON.parse reproduces the same container shape).
    const live = JSON.parse(json) as unknown;
    assert.equal(
      isR1WireEdgeEvent(live),
      shouldPass,
      `is*Event parity with parse for ${label}`,
    );
  }

  // The admitted side also works when the innermost container carries a scalar
  // leaf (the counter counts containers, not leaves): root + 127 arrays with
  // a number at the center is still exactly 128 containers.
  let leafChain: unknown = 0;
  for (let i = 0; i < 127; i += 1) {
    leafChain = [leafChain];
  }
  const leafDoc = { kind: "clearLabel", deep: leafChain };
  assert.equal(isR1WireEdgeEvent(leafDoc), true, "128 containers with scalar leaf -> is*Event true");
  const leafEv = parse(JSON.stringify(leafDoc));
  assert.equal(leafEv.kind, "clearLabel", "128 containers with scalar leaf -> parse true");
});

// ── Generator-level synthetic proofs (CLI generate -> strict tsc -> runtime) ──

const R7_PROTO_KEY_SPEC = `protocol R7ProtoKey version 1 {
    // R7 P1 #6: a wire field literally named \`__proto__\` must be emitted as
    // a COMPUTED property key on every target so prototype pollution cannot
    // hijack the parse/apply/default object literals.
    event protoProbe {
        __proto__: String;
        label: String;
    }

    state ProtoBoard {
        __proto__: String = "base";
        label: String = "init";
    }

    fold on protoProbe {
        set __proto__ = event.__proto__;
        set label = event.label;
    }
}
`;

const R7_NAME_COLLISION_SPEC = `protocol R7Collide version 1 {
    // R7 P1 #4: spec-declared identifiers deliberately collide with the
    // generator's allocated internal names:
    //  - \`DslNumToken\` is the TS number-token wrapper TYPE base name; the
    //    allocator must rename the internal type to \`DslNumToken_0\` while
    //    keeping the spec enum export \`DslNumToken\`.
    //  - \`R7CollideEventVisitor\` is the Rust hand-written event visitor
    //    struct base name; the Rust allocator uses the CamelCase direct-digit
    //    suffix \`R7CollideEventVisitor0\` (proven in the Rust integration
    //    test under bare rustc -D warnings).
    enum DslNumToken { Alpha, Beta }

    enum R7CollideEventVisitor { One, Two }

    event collideProbe {
        n: Int;
        tok: DslNumToken;
    }

    state CollideBoard {
        count: Int = 0;
        phase: R7CollideEventVisitor = R7CollideEventVisitor.One;
    }

    fold on collideProbe {
        set count = event.n;
    }
}
`;

const R7_HEARTBEAT_SPEC = `protocol R7Heartbeat version 1 {
    // R7 P1 #5: a spec with NO Int/TimestampMs anywhere must omit the
    // conditional exact-int kit (\`dslExactInt\`) and the canon helper
    // (\`dslCanonInt\`), yet still pass strict tsc and behave at runtime
    // (ping flips ok to true).
    state Alive {
        ok: Bool = false;
    }

    event ping {
    }

    fold on ping {
        set ok = true;
    }
}
`;

function resolveSpawnDslBin(): string | null {
  const candidates: Array<string | undefined> = [
    process.env.SPAWN_DSL_BIN,
    process.env.CARGO_TARGET_DIR ? join(process.env.CARGO_TARGET_DIR, "debug", "spawn-dsl") : undefined,
    join(REPO_ROOT, "target", "debug", "spawn-dsl"),
    join(REPO_ROOT, "..", "target-w2-dsl", "debug", "spawn-dsl"),
    join(REPO_ROOT, "..", "target", "debug", "spawn-dsl"),
  ];
  for (const candidate of candidates) {
    if (candidate && existsSync(candidate)) return candidate;
  }
  return null;
}

function runFoldCompile(specPath: string, outDir: string): void {
  const args = ["fold", "compile", specPath, "--out-dir", outDir];
  const bin = resolveSpawnDslBin();
  if (bin) {
    execFileSync(bin, args, { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
    return;
  }
  // Portable fallback: build/run the generator through cargo from the repo.
  execFileSync(
    "cargo",
    ["run", "--offline", "--locked", "-q", "-p", "spawn-dsl", "--", ...args],
    { cwd: REPO_ROOT, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
  );
}

function runStrictTscProof(tsPath: string): void {
  const tscJs = join(REPO_ROOT, "web", "node_modules", "typescript", "bin", "tsc");
  try {
    execFileSync(
      process.execPath,
      [
        tscJs,
        "--noEmit",
        "--strict",
        "--noUnusedLocals",
        "--noUnusedParameters",
        "--target",
        "ES2022",
        "--module",
        "ESNext",
        "--moduleResolution",
        "bundler",
        "--isolatedModules",
        "--skipLibCheck",
        tsPath,
      ],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
  } catch (error) {
    const e = error as { stdout?: unknown; stderr?: unknown; message?: string };
    const detail = [e.stdout, e.stderr]
      .map((chunk) => (typeof chunk === "string" ? chunk : ""))
      .filter((chunk) => chunk.length > 0)
      .join("\n");
    const fallback = e.message ?? String(error);
    throw new Error(`strict tsc proof failed for generated artifact ${tsPath}:\n${detail || fallback}`);
  }
}

/// Run the same standalone strict tsc invocation as `runStrictTscProof` but
/// return the combined diagnostics text instead of throwing, so a proof test
/// can assert on specific diagnostics (e.g. the absence of TS2315).
function runStrictTscDiagnostics(tsPath: string): string {
  const tscJs = join(REPO_ROOT, "web", "node_modules", "typescript", "bin", "tsc");
  try {
    execFileSync(
      process.execPath,
      [
        tscJs,
        "--noEmit",
        "--strict",
        "--noUnusedLocals",
        "--noUnusedParameters",
        "--target",
        "ES2022",
        "--module",
        "ESNext",
        "--moduleResolution",
        "bundler",
        "--isolatedModules",
        "--skipLibCheck",
        tsPath,
      ],
      { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
    return "";
  } catch (error) {
    const e = error as { stdout?: unknown; stderr?: unknown };
    return [e.stdout, e.stderr]
      .map((chunk) => (typeof chunk === "string" ? chunk : ""))
      .filter((chunk) => chunk.length > 0)
      .join("\n");
  }
}

interface SyntheticTsArtifact {
  dir: string;
  tsPath: string;
  source: string;
  mod: Record<string, any>;
}

async function compileSyntheticTs(specSource: string, stem: string): Promise<SyntheticTsArtifact> {
  const dir = mkdtempSync(join(tmpdir(), `r7-web-${stem}-`));
  const specPath = join(dir, `${stem}.fold`);
  const outDir = join(dir, "out");
  writeFileSync(specPath, specSource, "utf8");
  try {
    runFoldCompile(specPath, outDir);
  } catch (error) {
    rmSync(dir, { recursive: true, force: true });
    const e = error as { stderr?: unknown; message?: string };
    const stderr = typeof e.stderr === "string" ? e.stderr : "";
    throw new Error(
      `synthetic fold compile failed for ${stem}: ${e.message ?? String(error)}\n${stderr}`,
    );
  }
  const tsPath = join(outDir, `${stem}.ts`);
  if (!existsSync(tsPath)) {
    rmSync(dir, { recursive: true, force: true });
    throw new Error(`expected generated TypeScript at ${tsPath}`);
  }
  const source = readFileSync(tsPath, "utf8");
  runStrictTscProof(tsPath);
  const mod = (await import(pathToFileURL(tsPath).href)) as Record<string, any>;
  return { dir, tsPath, source, mod };
}

test("r7 synthetic P1#6 strict-tsc proof: computed __proto__ keys never pollute", async () => {
  const art = await compileSyntheticTs(R7_PROTO_KEY_SPEC, "r7_proto_key");
  try {
    // All three runtime literal sites use the computed form.
    assert.match(art.source, /\["__proto__"\]: "base"/);
    assert.match(art.source, /\["__proto__"\]: dslF0/);
    assert.match(art.source, /\["__proto__"\]: event\["__proto__"\]/);

    const m = art.mod;
    const guardDoc = JSON.parse('{"kind":"protoProbe","__proto__":"value","label":"L"}') as unknown;
    assert.equal(m.isR7ProtoKeyEvent(guardDoc), true);
    assert.ok(Object.hasOwn(guardDoc as object, "__proto__"));
    assert.equal((guardDoc as Record<string, string>)["__proto__"], "value");
    assert.equal(Object.getPrototypeOf(guardDoc), Object.prototype);

    const parsed = m.parseR7ProtoKeyEventJson(
      '{"kind":"protoProbe","__proto__":"value","label":"L"}',
    );
    assert.ok(Object.hasOwn(parsed, "__proto__"));
    assert.equal(parsed["__proto__"], "value");
    assert.equal(parsed.label, "L");
    assert.equal(Object.getPrototypeOf(parsed), Object.prototype);

    const board = m.defaultProtoBoard();
    assert.ok(Object.hasOwn(board, "__proto__"));
    assert.equal(board["__proto__"], "base");
    assert.equal(board.label, "init");
    assert.equal(Object.getPrototypeOf(board), Object.prototype);

    const injected = m.parseR7ProtoKeyEventJson(
      '{"kind":"protoProbe","__proto__":"injected","label":"M"}',
    );
    const next = m.applyR7ProtoKeyEvent(m.defaultProtoBoard(), injected);
    assert.ok(Object.hasOwn(next, "__proto__"));
    assert.equal(next["__proto__"], "injected");
    assert.equal(next.label, "M");
    assert.equal(Object.getPrototypeOf(next), Object.prototype);
    assert.equal((Object.prototype as Record<string, unknown>).polluted, undefined);
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

test("r7 synthetic P1#4 strict-tsc proof: allocator collision keeps spec export", async () => {
  const art = await compileSyntheticTs(R7_NAME_COLLISION_SPEC, "r7_name_collision");
  try {
    // The spec enum export keeps the declared name; the internal number-token
    // wrapper type is allocated the `_0` suffix.
    assert.match(art.source, /export type DslNumToken = "alpha" \| "beta";/);
    assert.match(art.source, /type DslNumToken_0 = \{ readonly \[dslNumSym\]: string \};/);
    assert.doesNotMatch(
      art.source,
      /(?:^|\n)type DslNumToken = \{ readonly \[dslNumSym\]: string \};/,
    );

    const m = art.mod;
    const ev = m.parseR7CollideEventJson(
      '{"kind":"collideProbe","n":9007199254740991.0,"tok":"alpha"}',
    );
    assert.equal(ev.kind, "collideProbe");
    assert.equal(ev.n, 9_007_199_254_740_991);
    assert.equal(ev.tok, "alpha");
    assert.equal(m.isR7CollideEvent({ kind: "collideProbe", n: 1, tok: "beta" }), true);
    assert.equal(m.isR7CollideEvent({ kind: "collideProbe", n: 1, tok: "nope" }), false);
    const next = m.applyR7CollideEvent(m.defaultCollideBoard(), ev);
    assert.equal(next.count, 9_007_199_254_740_991);
    assert.equal(next.phase, "one");

    const negZero = m.parseR7CollideEventJson('{"kind":"collideProbe","n":-0,"tok":"beta"}');
    assert.ok(Object.is(negZero.n, 0));
    assert.throws(
      () => m.parseR7CollideEventJson('{"kind":"collideProbe","n":1e131072,"tok":"alpha"}'),
      /PostgreSQL numeric limits \(weight\)/,
    );
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

test("r7 synthetic P1#5 strict-tsc proof: Heartbeat omits conditional int kit", async () => {
  const art = await compileSyntheticTs(R7_HEARTBEAT_SPEC, "r7_heartbeat");
  try {
    // No Int/TimestampMs anywhere: the exact-int decoder and canon wrapper
    // must not be emitted, while the PG admission predicate stays in the
    // generic number parser.
    assert.doesNotMatch(art.source, /dslExactInt/);
    assert.doesNotMatch(art.source, /dslCanonInt/);
    assert.match(art.source, /function dslPgNumberOk/);

    const m = art.mod;
    const state0 = m.defaultAlive();
    assert.equal(state0.ok, false);
    assert.equal(m.isR7HeartbeatEvent({ kind: "ping" }), true);
    assert.equal(m.isR7HeartbeatEvent({ kind: "ping", extra: 1 }), true);
    const ev = m.parseR7HeartbeatEventJson('{"kind":"ping"}');
    assert.equal(ev.kind, "ping");
    const state1 = m.applyR7HeartbeatEvent(state0, ev);
    assert.equal(state1.ok, true);
    assert.equal(state0.ok, false, "apply must be pure");
    assert.throws(
      () => m.parseR7HeartbeatEventJson('{"kind":"nope"}'),
      /unknown event kind: nope/,
    );
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

// ── R9 final-fix synthetic proofs (PR #449 R9) ───────────────────────────

// R9 P1: the exact Codex R8 finding — a protocol whose state is literally
// named `Set` emits `export interface Set { ok: boolean }`, which shadows the
// global generic `Set` inside the generated module. The wire guard must reach
// the intrinsic through `globalThis.Set` so strict tsc reports zero TS2315.
const R9_SET_SHADOW_SPEC = `protocol Demo version 1 {
  event ping {}
  state Set { ok: Bool = false; }
  fold on ping { set ok = true; }
}
`;

test("r9 synthetic P1 strict-tsc proof: state Set shadowing yields zero TS2315 and works at runtime", async () => {
  const art = await compileSyntheticTs(R9_SET_SHADOW_SPEC, "r9_set_shadow");
  try {
    // The generated module declares the spec state type `Set` ...
    assert.match(art.source, /export interface Set \{\s*ok: boolean;\s*\}/);
    // ... while every intrinsic Set reference is qualified via globalThis.
    assert.match(
      art.source,
      /function wireDocOk\(dslRaw: unknown, dslDepth: number = 1, dslSeen\?: globalThis\.Set<object>\): boolean/,
    );
    assert.match(
      art.source,
      /const dslAncestors: globalThis\.Set<object> = dslSeen \?\? new globalThis\.Set<object>\(\);/,
    );
    assert.match(
      art.source,
      /const KNOWN_DEMO_KINDS = new globalThis\.Set<string>\(\["ping"\]\);/,
    );
    // No unqualified generic Set reference (type or constructor) remains.
    assert.doesNotMatch(art.source, /(?:^|[^.\w$])Set</);
    assert.doesNotMatch(art.source, /new Set\(/);

    // Explicit standalone strict-tsc diagnostic sweep: the compileSyntheticTs
    // helper already ran this exact tsc invocation (and would have thrown on
    // any error); here we additionally pin the absence of TS2315 and require
    // a completely clean diagnostic stream.
    const diagnostics = runStrictTscDiagnostics(art.tsPath);
    assert.doesNotMatch(diagnostics, /TS2315/, `strict tsc must not report TS2315:\n${diagnostics}`);
    assert.equal(diagnostics.trim(), "", `strict standalone tsc must be clean:\n${diagnostics}`);

    const m = art.mod;
    const state0 = m.defaultSet();
    assert.deepEqual(state0, { ok: false }, "default Set board");
    assert.equal(m.isDemoEvent({ kind: "ping" }), true, "fieldless ping passes the guard");
    assert.equal(m.isDemoEvent({ kind: "ping", ignored: 1 }), true, "ignored fields allowed");
    const ev = m.parseDemoEventJson('{"kind":"ping"}');
    assert.equal(ev.kind, "ping");
    const state1 = m.applyDemoEvent(state0, ev);
    assert.equal(state1.ok, true, "fold flips Set.ok to true");
    assert.equal(state0.ok, false, "apply must be pure");

    // R9 P2 parity on the very artifact whose wireDocOk was just fixed:
    // root + 127 arrays = 128 containers passes both paths; root + 128 arrays
    // = 129 containers with an empty innermost array is rejected by both.
    const passDoc = { kind: "ping", deep: emptyInnermostArrayChain(127) };
    assert.equal(m.isDemoEvent(passDoc), true, "Demo: 128 containers -> isDemoEvent true");
    assert.doesNotThrow(
      () => m.parseDemoEventJson(JSON.stringify(passDoc)),
      "Demo: 128 containers -> parseDemoEventJson admits",
    );
    const rejectDoc = { kind: "ping", deep: emptyInnermostArrayChain(128) };
    assert.equal(m.isDemoEvent(rejectDoc), false, "Demo: 129 containers empty-inner -> isDemoEvent false");
    assert.throws(
      () => m.parseDemoEventJson(JSON.stringify(rejectDoc)),
      /JSON nesting depth exceeded/,
      "Demo: 129 containers empty-inner -> parseDemoEventJson rejects",
    );
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

// ── R10 final-fix synthetic proofs (PR #449 R10) ─────────────────────────

// R10 P1 (the last Codex High on PR #449): the TS codegen emitted unqualified
// intrinsic globals in BOTH type and value positions (`Record<string,
// unknown>`, `Array<...>`, `Array.isArray`, `Object.keys`, `new Set`,
// `Number.isSafeInteger`, `Symbol(...)`, `throw new SyntaxError`, ...). A
// FoldSpec that declares a `state` or `enum` with one of those uppercase
// names binds a module-scope declaration that shadows the intrinsic, so strict
// tsc fails with TS2315 ("Type 'Record' is not generic") or TS2304. The
// generator now reaches every intrinsic through `globalThis.`; the four specs
// below are the exhaustive proof: each is compiled to REAL TypeScript via the
// spawn-dsl binary and checked with the exact strict standalone tsc flags,
// then exercised at runtime through the generated guard/parser/apply.

const R10_SHADOW_RECORD_SPEC = `protocol ShadowRecord version 1 {
  event recordProbe {
    nums: List<Int>;
    label: String;
    n: Int;
  }

  state Record {
    items: Option<List<Int>> = null;
    label: String = "rec";
    count: Int = 0;
  }

  fold on recordProbe {
    set items = event.nums;
    set label = event.label;
    set count = event.n;
  }
}
`;

const R10_SHADOW_ARRAY_SPEC = `protocol ShadowArray version 1 {
  event arrayProbe {
    flags: List<Bool>;
    nums: List<Int>;
    name: String;
  }

  state Array {
    flags: Option<List<Bool>> = null;
    nums: Option<List<Int>> = null;
    name: String = "arr";
  }

  fold on arrayProbe {
    set flags = event.flags;
    set nums = event.nums;
    set name = event.name;
  }
}
`;

const R10_SHADOW_SWEEP_SPEC = `protocol ShadowSweep version 1 {
  enum Error { Fail, Warn }
  enum SyntaxError { BadJson }
  enum RangeError { TooBig }
  enum Number { One, Two }
  enum String { Alpha, Beta }
  enum JSON { Obj, Arr }
  enum Symbol { Brand }
  enum Set { Member }

  event sweepProbe {
    err: Error;
    se: SyntaxError optional;
    re: RangeError;
    num: Number;
    str: String;
    js: JSON;
    sym: Symbol;
    set: Set;
    ints: List<Int>;
    bools: List<Bool>;
    opts: Option<String>;
    maybe: Int optional;
    n: Int;
  }

  state Object {
    lastErr: Option<Error> = null;
    phase: String = "idle";
    count: Int = 0;
    flags: Option<List<Bool>> = null;
  }

  fold on sweepProbe {
    set lastErr = event.err;
    set phase = event.str;
    set count = event.n;
    set flags = event.bools;
  }
}
`;

const R10_SHADOW_ENUM_GENERICS_SPEC = `protocol ShadowEnumGenerics version 1 {
  enum Record { Alpha, Beta }
  enum Array { One, Two }

  event enumProbe {
    rec: Record;
    arr: Array optional;
    nums: List<Int>;
    maybe: Option<Record>;
  }

  state EnumBoard {
    current: Record = Record.Alpha;
    picked: Option<Array> = null;
    nums: Option<List<Int>> = null;
  }

  fold on enumProbe {
    set current = event.rec;
    set picked = event.arr;
    set nums = event.nums;
  }
}
`;

/// R10 shared gate: the standalone strict tsc diagnostic stream must be empty
/// (compileSyntheticTs already ran the same proof and would have thrown, but we
/// re-run to assert the exact zero-diagnostic contract and name TS2315/2304),
/// and every generic intrinsic that the spec could shadow must appear only in
/// `globalThis.<Name><...>` form — never as a bare `<Name><...>` application.
function assertR10CleanShadowArtifact(
  art: SyntheticTsArtifact,
  stem: string,
  genericNames: readonly string[],
): void {
  const diagnostics = runStrictTscDiagnostics(art.tsPath);
  assert.equal(
    diagnostics.trim(),
    "",
    `R10 ${stem}: strict standalone tsc must report zero diagnostics:\n${diagnostics}`,
  );
  assert.doesNotMatch(
    diagnostics,
    /TS2315|TS2304|TS2552|TS2322/,
    `R10 ${stem}: shadow/type diagnostics must be absent:\n${diagnostics}`,
  );
  for (const name of genericNames) {
    assert.doesNotMatch(
      art.source,
      new RegExp(`(?:^|[^.\\w$])${name}<`),
      `R10 ${stem}: bare generic ${name}<...> must be qualified via globalThis`,
    );
    assert.match(
      art.source,
      new RegExp(`globalThis\\.${name}<`),
      `R10 ${stem}: expected globalThis.${name}<...> emission`,
    );
  }
}

test("r10 P1 (a): state Record with List<Int>/String fields compiles strict-clean and folds", async () => {
  const art = await compileSyntheticTs(R10_SHADOW_RECORD_SPEC, "r10_shadow_record");
  try {
    assertR10CleanShadowArtifact(art, "shadow_record", ["Record", "Array", "Set"]);
    // The shadowing state interface keeps its declared module-scope name ...
    assert.ok(art.source.includes("export interface Record {"), "state Record interface emitted");
    assert.ok(
      art.source.includes('items: globalThis.Array<number> | null;'),
      "List<Int> state field is globalThis.Array<number>",
    );
    // ... while every intrinsic reference is qualified, including the Symbol
    // brand whose const must stay unannotated so const inference yields the
    // `unique symbol` needed by the computed-key token wrapper.
    assert.ok(
      art.source.includes('const dslNumSym = globalThis.Symbol("dslExactNumber");'),
      "exact-number Symbol brand is globalThis-qualified and unannotated",
    );
    assert.ok(
      !art.source.includes("const dslNumSym: unique symbol = Symbol("),
      "old unqualified annotated Symbol brand must be gone",
    );
    assert.ok(art.source.includes("globalThis.Object.create(null) as globalThis.Record<string, unknown>"));
    assert.ok(art.source.includes("throw new globalThis.SyntaxError("));

    const m = art.mod;
    assert.deepEqual(m.defaultRecord(), { items: null, label: "rec", count: 0 });
    const doc = { kind: "recordProbe", nums: [1, 2, 3], label: "hi", n: 5 };
    assert.equal(m.isShadowRecordEvent(doc), true, "well-formed Record-shadow event passes guard");
    const ev = m.parseShadowRecordEventJson(JSON.stringify(doc));
    assert.deepEqual(ev, { kind: "recordProbe", nums: [1, 2, 3], label: "hi", n: 5 });
    const state0 = m.defaultRecord();
    const next = m.applyShadowRecordEvent(state0, ev);
    assert.deepEqual(next, { items: [1, 2, 3], label: "hi", count: 5 });
    assert.deepEqual(state0, { items: null, label: "rec", count: 0 }, "apply must be pure");
    // The qualified safe-integer predicate still rejects out-of-range Ints.
    assert.equal(
      m.isShadowRecordEvent({ ...doc, n: Number.MAX_SAFE_INTEGER + 1 }),
      false,
      "unsafe integer rejected through globalThis.Number.isSafeInteger",
    );
    assert.equal(m.isShadowRecordEvent({ ...doc, nums: [1, "x"] }), false, "List<Int> element check");
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

test("r10 P1 (b): state Array with List<Bool>/List<Int> fields compiles strict-clean and folds", async () => {
  const art = await compileSyntheticTs(R10_SHADOW_ARRAY_SPEC, "r10_shadow_array");
  try {
    assertR10CleanShadowArtifact(art, "shadow_array", ["Record", "Array", "Set"]);
    assert.ok(art.source.includes("export interface Array {"), "state Array interface emitted");
    assert.ok(
      art.source.includes("flags: globalThis.Array<boolean> | null;"),
      "List<Bool> state field is globalThis.Array<boolean>",
    );
    assert.ok(
      art.source.includes('globalThis.Array.isArray(rec["flags"])'),
      "List<Bool> guard uses globalThis.Array.isArray",
    );
    assert.ok(
      art.source.includes('globalThis.Array.isArray(rec["nums"])'),
      "List<Int> guard uses globalThis.Array.isArray",
    );
    assert.ok(art.source.includes("function dslDecodeT") && art.source.includes(": globalThis.Array<"));

    const m = art.mod;
    assert.deepEqual(m.defaultArray(), { flags: null, nums: null, name: "arr" });
    const doc = { kind: "arrayProbe", flags: [true, false], nums: [10, 20], name: "arr" };
    assert.equal(m.isShadowArrayEvent(doc), true);
    const ev = m.parseShadowArrayEventJson(JSON.stringify(doc));
    assert.deepEqual(ev, doc);
    const next = m.applyShadowArrayEvent(m.defaultArray(), ev);
    assert.deepEqual(next, { flags: [true, false], nums: [10, 20], name: "arr" });
    assert.equal(m.isShadowArrayEvent({ ...doc, flags: [true, "no"] }), false, "List<Bool> rejects strings");
    assert.equal(m.isShadowArrayEvent({ ...doc, nums: [1.5] }), false, "List<Int> rejects non-integers");
    assert.equal(m.isShadowArrayEvent({ ...doc, flags: "nope" }), false, "non-array List rejected");
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

test("r10 P1 (c): state Object plus eight shadowing enums sweeps every intrinsic site", async () => {
  const art = await compileSyntheticTs(R10_SHADOW_SWEEP_SPEC, "r10_shadow_sweep");
  try {
    assertR10CleanShadowArtifact(art, "shadow_sweep", ["Record", "Array", "Set"]);
    // All eight uppercase enum shadows are declared as module-scope types ...
    for (const decl of [
      'export type Error = "fail" | "warn";',
      'export type SyntaxError = "bad_json";',
      'export type RangeError = "too_big";',
      'export type Number = "one" | "two";',
      'export type String = "alpha" | "beta";',
      'export type JSON = "obj" | "arr";',
      'export type Symbol = "brand";',
      'export type Set = "member";',
    ]) {
      assert.ok(art.source.includes(decl), `shadow enum declaration emitted: ${decl}`);
    }
    assert.ok(art.source.includes("export interface Object {"), "state Object interface emitted");
    // ... and the full value-position inventory is qualified as well.
    for (const literal of [
      "globalThis.Object.keys(",
      "globalThis.Object.prototype.hasOwnProperty.call(",
      "globalThis.Object.create(null)",
      "new globalThis.Set<object>",
      "new globalThis.Set<string>([",
      "globalThis.Number.isInteger(",
      "globalThis.Number.isSafeInteger(",
      "globalThis.Number(dslDigits)",
      "globalThis.String.fromCharCode(",
      'globalThis.String(dslNode)',
      'globalThis.Symbol("dslExactNumber")',
      "globalThis.BigInt(",
      "globalThis.parseInt(",
      "throw new globalThis.SyntaxError(",
      "throw new globalThis.TypeError(",
      "throw new globalThis.RangeError(",
    ]) {
      assert.ok(art.source.includes(literal), `qualified intrinsic site emitted: ${literal}`);
    }
    // No unqualified constructor/function call for the shadowed value globals.
    assert.doesNotMatch(art.source, /throw new SyntaxError\(/);
    assert.doesNotMatch(art.source, /throw new TypeError\(/);
    assert.doesNotMatch(art.source, /throw new RangeError\(/);
    assert.doesNotMatch(art.source, /[^.]\bSymbol\("/);
    assert.doesNotMatch(art.source, /[^.]\bBigInt\(/);

    const m = art.mod;
    assert.deepEqual(m.defaultObject(), { lastErr: null, phase: "idle", count: 0, flags: null });
    const doc = {
      kind: "sweepProbe",
      err: "fail",
      se: "bad_json",
      re: "too_big",
      num: "one",
      str: "alpha",
      js: "obj",
      sym: "brand",
      set: "member",
      ints: [1, 2, 3],
      bools: [true, false],
      opts: "hello",
      maybe: 7,
      n: 42,
    };
    assert.equal(m.isShadowSweepEvent(doc), true, "full shadow-sweep event passes guard");
    const ev = m.parseShadowSweepEventJson(JSON.stringify(doc));
    assert.equal(ev.kind, "sweepProbe");
    assert.deepEqual(ev.ints, [1, 2, 3]);
    const next = m.applyShadowSweepEvent(m.defaultObject(), ev);
    assert.deepEqual(
      next,
      { lastErr: "fail", phase: "alpha", count: 42, flags: [true, false] },
      "all four fold assignments land with snake-cased enum wire values",
    );
    // Enum shadows are validated through their emitted *_VALUES sets and the
    // qualified RangeError decoder path.
    assert.equal(m.isShadowSweepEvent({ ...doc, err: "not_a_variant" }), false, "unknown Error variant rejected");
    assert.equal(m.isShadowSweepEvent({ ...doc, set: "member" }), true, "known Set enum wire value accepted");
    assert.throws(
      () => m.parseShadowSweepEventJson(JSON.stringify({ ...doc, re: "nope" })),
      /unknown RangeError variant: nope/,
      "unknown RangeError enum variant throws the qualified globalThis.RangeError",
    );
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});

test("r10 P1 (d): explicit enum Record/Array shadowing (type aliases) is strict-clean and decodes", async () => {
  const art = await compileSyntheticTs(R10_SHADOW_ENUM_GENERICS_SPEC, "r10_shadow_enum_generics");
  try {
    assertR10CleanShadowArtifact(art, "shadow_enum_generics", ["Record", "Array", "Set"]);
    // The explicit `enum Record` / `enum Array` declarations bind module-scope
    // TYPE names that shadow the generic utility types in type space; the
    // generated enum aliases/value sets are still emitted verbatim.
    assert.ok(art.source.includes('export type Record = "alpha" | "beta";'));
    assert.ok(art.source.includes('export type Array = "one" | "two";'));
    assert.ok(art.source.includes('export const RECORD_VALUES: readonly string[] = ["alpha", "beta"];'));
    assert.ok(art.source.includes('export const ARRAY_VALUES: readonly string[] = ["one", "two"];'));
    // The enum-typed fields reference the local aliases bare (intended), while
    // every generic intrinsic stays qualified.
    assert.ok(art.source.includes("rec: Record;"));
    assert.ok(art.source.includes("picked: Array | null;"));

    const m = art.mod;
    assert.deepEqual(m.defaultEnumBoard(), { current: "alpha", picked: null, nums: null });
    const doc = {
      kind: "enumProbe",
      rec: "alpha",
      arr: "one",
      nums: [1, 2],
      maybe: "beta",
    };
    assert.equal(m.isShadowEnumGenericsEvent(doc), true);
    const ev = m.parseShadowEnumGenericsEventJson(JSON.stringify(doc));
    assert.deepEqual(ev, doc);
    const next = m.applyShadowEnumGenericsEvent(m.defaultEnumBoard(), ev);
    assert.deepEqual(next, { current: "alpha", picked: "one", nums: [1, 2] });
    assert.equal(m.isShadowEnumGenericsEvent({ ...doc, rec: "gamma" }), false, "unknown enum Record variant rejected");
    assert.equal(m.isShadowEnumGenericsEvent({ ...doc, maybe: "gamma" }), false, "Option<Record> presence+enum check");
    assert.throws(
      () => m.parseShadowEnumGenericsEventJson(JSON.stringify({ ...doc, arr: "three" })),
      /unknown Array variant: three/,
      "unknown enum Array variant names the shadowed enum in the message",
    );
  } finally {
    rmSync(art.dir, { recursive: true, force: true });
  }
});
