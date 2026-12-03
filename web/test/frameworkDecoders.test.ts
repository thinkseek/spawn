import assert from "node:assert/strict";
import { test } from "node:test";

import {
  DecodeError,
  decode,
  decodeArray,
  decodeBoolean,
  decodeFiniteNumber,
  decodeLiteral,
  decodeNullable,
  decodeObjectList,
  decodeOptional,
  decodeRecord,
  decodeSafeInt,
  decodeShape,
  decodeString,
  decodeTaggedUnion,
  decodeWireString,
  decodeOrNull,
  decodeOrDefault,
  describeValue,
  tryDecode,
  wireStringIssue,
  MAX_DECODE_DEPTH,
} from "../src/framework/decoders.ts";
import type { Decoder } from "../src/framework/decoders.ts";

test("primitive decoders accept their types and reject the rest with paths", () => {
  assert.equal(decode(decodeString, "ok"), "ok");
  assert.throws(
    () => decode(decodeString, 42),
    (error: unknown) => error instanceof DecodeError && error.path === "$" && /expected string/.test(error.message),
  );
  assert.equal(decode(decodeBoolean, true), true);
  assert.throws(() => decode(decodeBoolean, "true"), DecodeError);
  assert.equal(decode(decodeFiniteNumber, 1.5), 1.5);
  for (const bad of [Number.NaN, Number.POSITIVE_INFINITY, Number.NEGATIVE_INFINITY, "1", null]) {
    assert.throws(() => decode(decodeFiniteNumber, bad), DecodeError, `finite number rejects ${String(bad)}`);
  }
});

test("decodeSafeInt enforces the exact safe-integer contract", () => {
  for (const good of [0, 1, -1, 42, Number.MAX_SAFE_INTEGER, Number.MIN_SAFE_INTEGER]) {
    assert.equal(decode(decodeSafeInt, good), good);
  }
  for (const bad of [1.5, -0.5, Number.MAX_SAFE_INTEGER + 1, Number.MIN_SAFE_INTEGER - 1, Number.NaN, Infinity, "7", true]) {
    assert.throws(() => decode(decodeSafeInt, bad), DecodeError, `safe int rejects ${String(bad)}`);
  }
});

test("wire strings reject NUL bytes and lone surrogates but accept emoji pairs", () => {
  assert.equal(wireStringIssue("plain text"), null);
  assert.equal(wireStringIssue("emoji 😀 ok"), null); // 😀 is a surrogate pair
  assert.match(wireStringIssue("a\0b") ?? "", /NUL/);
  assert.match(wireStringIssue("lone high \ud800 end") ?? "", /lone high/);
  assert.match(wireStringIssue("lone low \udc00 end") ?? "", /lone low/);
  const wire = decodeWireString();
  assert.equal(decode(wire, "ok"), "ok");
  assert.throws(() => decode(wire, "a\0b"), /invalid wire string/);
  const capped = decodeWireString(3);
  assert.equal(decode(capped, "abc"), "abc");
  assert.throws(() => decode(capped, "abcd"), /max length 3/);
  assert.throws(() => decode(decodeWireString(), 123), /expected string/);
});

test("decodeRecord asserts plain objects", () => {
  assert.deepEqual(decode(decodeRecord, { a: 1 }), { a: 1 });
  for (const bad of [null, [], "x", 42, true]) {
    assert.throws(() => decode(decodeRecord, bad), DecodeError);
  }
});

test("recursive walks reject cyclic object and array graphs", () => {
  // A walker that holds the shared ancestor set while descending, like the
  // traversing combinators do.
  const walk: Decoder<unknown> = (raw, ctx) => {
    if (Array.isArray(raw)) return decodeArray(walk)(raw, ctx);
    if (raw !== null && typeof raw === "object") {
      if (ctx.seen.has(raw)) throw new DecodeError("$", "cyclic object reference");
      ctx.seen.add(raw);
      try {
        const record = raw as Record<string, unknown>;
        for (const key of Object.keys(record)) {
          walk(record[key], { path: [...ctx.path, key], depth: ctx.depth + 1, seen: ctx.seen });
        }
        return record;
      } finally {
        ctx.seen.delete(raw);
      }
    }
    return raw;
  };
  const cyclicObject: Record<string, unknown> = { name: "cycle" };
  cyclicObject.self = cyclicObject;
  assert.throws(() => decode(walk, cyclicObject), /cyclic/);
  const cyclicArray: unknown[] = [];
  cyclicArray.push(cyclicArray);
  assert.throws(() => decode(walk, cyclicArray), /cyclic/);

  // decodeShape itself guards a cycle reached through a nested shape.
  const shapeCycle: Record<string, unknown> = {};
  shapeCycle.self = shapeCycle;
  const recursiveShape: Decoder<unknown> = (raw, ctx) =>
    decodeShape({ self: decodeOptional(recursiveShape) })(raw, ctx);
  assert.throws(() => decode(recursiveShape, shapeCycle), /cyclic/);
});

test("decodeArray maps elements and reports element paths", () => {
  const ids = decodeArray(decodeSafeInt);
  assert.deepEqual(decode(ids, [1, 2, 3]), [1, 2, 3]);
  assert.throws(
    () => decode(ids, [1, "two", 3]),
    (error: unknown) => error instanceof DecodeError && error.path === "$[1]",
  );
  assert.throws(() => decode(ids, { 0: 1 }), /expected array/);
  const capped = decodeArray(decodeString, { maxLength: 2 });
  assert.deepEqual(decode(capped, ["a", "b"]), ["a", "b"]);
  assert.throws(() => decode(capped, ["a", "b", "c"]), /max length 2/);
});

test("nullable and optional combinators", () => {
  const nullableNumber = decodeNullable(decodeFiniteNumber);
  assert.equal(decode(nullableNumber, null), null);
  assert.equal(decode(nullableNumber, 3), 3);
  assert.throws(() => decode(nullableNumber, "x"), DecodeError);

  const optionalString = decodeOptional(decodeString);
  assert.equal(decode(optionalString, undefined), undefined);
  assert.equal(decode(optionalString, "x"), "x");
  assert.throws(() => decode(optionalString, null), DecodeError);
});

test("decodeLiteral accepts only the listed values", () => {
  const filter = decodeLiteral("all", "key", "issues");
  assert.equal(decode(filter, "key"), "key");
  assert.throws(() => decode(filter, "other"), /expected one of/);
  const flag = decodeLiteral(true, false);
  assert.equal(decode(flag, false), false);
  assert.throws(() => decode(flag, 1), DecodeError);
});

test("decodeShape validates fields with nested paths and ignores unknown fields", () => {
  const memory = decodeShape({
    available_bytes: decodeNullable(decodeFiniteNumber),
    total_bytes: decodeNullable(decodeFiniteNumber),
    warn_bytes: decodeFiniteNumber,
  });
  const value = decode(memory, {
    available_bytes: 9 * 1024 ** 3,
    total_bytes: null,
    warn_bytes: 4 * 1024 ** 3,
    extra: "ignored",
  });
  assert.deepEqual(value, {
    available_bytes: 9 * 1024 ** 3,
    total_bytes: null,
    warn_bytes: 4 * 1024 ** 3,
  });
  assert.throws(
    () => decode(memory, { available_bytes: "lots", total_bytes: null, warn_bytes: 1 }),
    (error: unknown) => error instanceof DecodeError && error.path === "$.available_bytes",
  );
  assert.throws(
    () => decode(memory, { available_bytes: 1, total_bytes: null }),
    /warn_bytes/,
  );
});

test("decodeShape installs a literal __proto__ spec key as an own data property (W5 #472)", () => {
  // A spec whose OWN key is literally "__proto__" (built via fromEntries /
  // parsed JSON, not an object literal — a literal `{ __proto__: d }` sets
  // the spec's prototype instead). The output must keep Object.prototype as
  // its prototype and carry the decoded value as a normal own field. Plain
  // assignment `out[key] = value` would invoke the inherited __proto__
  // setter and hand the decoded object to the result's prototype.
  const protoField = decodeShape({ evil: decodeBoolean });
  const spec = Object.fromEntries([
    ["__proto__", protoField],
    ["name", decodeString],
  ]) as Record<string, Decoder<unknown>>;
  assert.deepEqual(Object.keys(spec).sort(), ["__proto__", "name"]);

  const raw = JSON.parse('{"__proto__":{"evil":true},"name":"gate"}') as unknown;
  const decoded = decode(decodeShape(spec), raw) as Record<string, unknown>;

  assert.equal(Object.getPrototypeOf(decoded), Object.prototype);
  assert.ok(
    Object.prototype.hasOwnProperty.call(decoded, "__proto__"),
    '"__proto__" must be an own data property, not a prototype mutation',
  );
  assert.deepEqual(decoded["__proto__"], { evil: true });
  assert.equal(decoded.name, "gate");
  assert.deepEqual(Object.keys(decoded).sort(), ["__proto__", "name"]);
  // The decoded attacker object became a field value, never a prototype of
  // any ordinary object.
  assert.equal(({} as Record<string, unknown>).evil, undefined);

  // A string-valued __proto__ field is likewise an own field.
  const stringSpec = Object.fromEntries([["__proto__", decodeString]]) as Record<
    string,
    Decoder<unknown>
  >;
  const stringDecoded = decode(decodeShape(stringSpec), JSON.parse('{"__proto__":"x"}'));
  assert.equal(Object.getPrototypeOf(stringDecoded), Object.prototype);
  assert.equal(stringDecoded["__proto__"], "x");
});

test("decodeTaggedUnion selects variants fail-closed", () => {
  const union = decodeTaggedUnion("kind", [
    {
      tag: "text",
      decode: decodeShape({ kind: decodeLiteral("text"), text: decodeWireString(200) }),
    },
    {
      tag: "number",
      decode: decodeShape({ kind: decodeLiteral("number"), value: decodeSafeInt }),
    },
  ]);
  assert.deepEqual(decode(union, { kind: "text", text: "hello" }), { kind: "text", text: "hello" });
  assert.deepEqual(decode(union, { kind: "number", value: 42 }), { kind: "number", value: 42 });
  assert.throws(() => decode(union, { kind: "weird" }), /unknown tag "weird"/);
  assert.throws(() => decode(union, { value: 1 }), /expected string tag/);
  assert.throws(() => decode(union, { kind: "number", value: 1.5 }), /\$\.value/);
  assert.throws(() => decode(union, { kind: "text", text: "a\0b" }), /invalid wire string/);
});

test("nested containers at the depth cap pass, one level deeper fails closed", () => {
  // A recursive walker that threads the shared context so the depth guard
  // fires across arbitrarily nested arrays.
  const tree: Decoder<unknown> = (raw, ctx) => {
    if (Array.isArray(raw)) return decodeArray(tree)(raw, ctx);
    return decodeString(raw, ctx);
  };
  const nest = (levels: number, leaf: unknown): unknown => {
    let value = leaf;
    for (let i = 0; i < levels; i += 1) value = [value];
    return value;
  };
  assert.doesNotThrow(() => decode(tree, nest(MAX_DECODE_DEPTH, "leaf")));
  assert.throws(() => decode(tree, nest(MAX_DECODE_DEPTH + 1, "leaf")), /depth/);
});

test("tryDecode and fail-soft wrappers", () => {
  const result = tryDecode(decodeSafeInt, "nope");
  assert.equal(result.ok, false);
  if (!result.ok) assert.ok(result.error instanceof DecodeError);
  const ok = tryDecode(decodeSafeInt, 7);
  assert.deepEqual(ok, { ok: true, value: 7 });

  const soft = decodeOrNull(decodeSafeInt);
  assert.equal(soft(3), 3);
  assert.equal(soft("x"), null);
  assert.equal(soft(null), null);

  const withDefault = decodeOrDefault(decodeBoolean, false);
  assert.equal(withDefault(true), true);
  assert.equal(withDefault("yes"), false);
});

test("decodeObjectList decodes a list of shapes", () => {
  const rows = decodeObjectList({
    mission: decodeSafeInt,
    text: decodeOptional(decodeString),
  });
  const parsed = decode(rows, [
    { mission: 1, text: "a" },
    { mission: 2 },
  ]);
  assert.deepEqual(parsed, [
    { mission: 1, text: "a" },
    { mission: 2, text: undefined },
  ]);
  assert.throws(() => decode(rows, [{ mission: "x" }]), /\$\[0\]\.mission/);
});

test("decoders compose into the resources normalization contract", () => {
  // Mirror normalizeMemory's exact fallback rule using the shared primitives.
  const optionalFinite = decodeOrNull(decodeFiniteNumber);
  const normalizeMemory = (value: unknown) => {
    const raw = decodeOrNull(decodeRecord)(value);
    if (!raw) return null;
    const warn = optionalFinite(raw.warn_bytes);
    return {
      available_bytes: optionalFinite(raw.available_bytes),
      total_bytes: optionalFinite(raw.total_bytes),
      warn_bytes: warn !== null && warn > 0 ? warn : 4 * 1024 ** 3,
    };
  };
  assert.deepEqual(
    normalizeMemory({ available_bytes: 9, total_bytes: 64, warn_bytes: 4 }),
    { available_bytes: 9, total_bytes: 64, warn_bytes: 4 },
  );
  assert.equal(normalizeMemory(null), null);
  assert.equal(normalizeMemory({ warn_bytes: -1 }).warn_bytes, 4 * 1024 ** 3);
  assert.deepEqual(normalizeMemory({ available_bytes: "x" }), {
    available_bytes: null,
    total_bytes: null,
    warn_bytes: 4 * 1024 ** 3,
  });
});

test("describeValue is bounded and never invokes hostile toString methods", () => {
  assert.equal(describeValue(null), "null");
  assert.equal(describeValue(undefined), "undefined");
  assert.equal(describeValue(true), "true");
  assert.equal(describeValue(false), "false");
  assert.equal(describeValue(42), "42");
  assert.equal(describeValue(Number.NaN), "NaN");
  assert.equal(describeValue(Number.POSITIVE_INFINITY), "Infinity");
  assert.equal(describeValue(123n), "123n");
  assert.equal(describeValue("abc"), '"abc"');
  assert.equal(describeValue(Symbol("secret")), "symbol");
  assert.equal(describeValue(() => undefined), "function");
  assert.equal(describeValue({}), "object");
  assert.equal(describeValue(Object.create(null)), "object");
  assert.equal(describeValue([1, 2, 3]), "array(length=3)");
  assert.equal(describeValue([]), "array(length=0)");

  // A string preview is length-capped and never runs unbounded formatting.
  const long = "x".repeat(200);
  const described = describeValue(long);
  assert.ok(described.startsWith('"xxx'));
  assert.match(described, /<\+152 chars>/);
  assert.ok(described.length < 120, "preview stays bounded");

  // An object whose toString throws must be tagged, not called.
  const throwing = {
    toString() {
      throw new Error("toString must not be called");
    },
  };
  assert.equal(describeValue(throwing), "object");

  // The JSON.parse poison shape: own `toString: null` shadows the prototype
  // method, so template interpolation / String() throws a raw TypeError.
  const poisoned = JSON.parse('{"toString":null}') as unknown;
  assert.equal(describeValue(poisoned), "object");
});

test("decodeSafeInt fails cleanly inside tryDecode for toString-poisoned objects (R2 P1-4)", () => {
  const poisoned = JSON.parse('{"toString":null}') as unknown;
  const fromJson = tryDecode(decodeSafeInt, poisoned);
  assert.equal(fromJson.ok, false);
  if (!fromJson.ok) assert.ok(fromJson.error instanceof DecodeError);

  const nullProto = Object.create(null) as unknown;
  const fromNullProto = tryDecode(decodeSafeInt, nullProto);
  assert.equal(fromNullProto.ok, false);
  if (!fromNullProto.ok) assert.ok(fromNullProto.error instanceof DecodeError);

  // The direct decoder throws DecodeError (not a raw TypeError).
  assert.throws(() => decode(decodeSafeInt, poisoned), DecodeError);
  assert.throws(() => decode(decodeSafeInt, nullProto), DecodeError);
});

test("decodeLiteral fails cleanly inside tryDecode for deeply nested containers (R2 P1-4)", () => {
  // Far beyond JSON.stringify's recursion limit: unbounded serialization in
  // the old error formatter escaped as a raw RangeError.
  let deep: unknown = "leaf";
  for (let i = 0; i < 200_000; i += 1) deep = [deep];
  const result = tryDecode(decodeLiteral("x"), deep);
  assert.equal(result.ok, false);
  if (!result.ok) {
    assert.ok(result.error instanceof DecodeError);
    assert.match(result.error.message, /expected one of/);
  }
  assert.throws(() => decode(decodeLiteral("x"), deep), DecodeError);

  // A deeply nested plain object hits the same bounded formatter path.
  let deepObject: Record<string, unknown> = { leaf: 1 };
  for (let i = 0; i < 200_000; i += 1) deepObject = { child: deepObject };
  const objectResult = tryDecode(decodeLiteral("x"), deepObject);
  assert.equal(objectResult.ok, false);
  if (!objectResult.ok) assert.ok(objectResult.error instanceof DecodeError);
});

test("decodeWireString rejects a trailing lone high surrogate and high-with-non-low (R2 Fix 5)", () => {
  const wire = decodeWireString();
  for (const bad of ["\uD83D", "a\uD83D", "\uD83Dx", "\uD83DA", "\uD83D\u0000"]) {
    const result = tryDecode(wire, bad);
    assert.equal(result.ok, false, `expected rejection for ${JSON.stringify(bad)}`);
    if (!result.ok) {
      assert.ok(result.error instanceof DecodeError);
      assert.match(result.error.message, /lone high surrogate/);
    }
    assert.match(wireStringIssue(bad) ?? "", /lone high surrogate/);
  }
  // A complete surrogate pair (emoji) and plain text still pass.
  assert.equal(tryDecode(wire, "😀").ok, true);
  assert.equal(tryDecode(wire, "ok 😀").ok, true);
});
