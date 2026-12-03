// Strict, composable runtime decoders for the web client framework (issue
// #389). They mirror the fail-closed contracts of the generated FoldSpec
// decoders (`web/src/generated/folds/*.ts`): safe integers only where an id
// or count is meant, finite numbers, wire strings free of NUL bytes and lone
// UTF-16 surrogates, a depth cap and cycle guards for nested containers.
//
// A decoder is a pure function `(raw, ctx) => value` that throws
// [`DecodeError`] with a JSON-pointer-ish path on the first problem. The
// combinators below build on that; [`decode`], [`tryDecode`] and
// [`decodeOrNull`] are the entry points used by normalizers and tests.
// Nothing here touches the DOM or React, so the whole module runs under
// `node --test`.

/** Maximum container nesting accepted (the FoldSpec wire cap is 128). */
export const MAX_DECODE_DEPTH = 128;

/** A decoding failure carrying the path where it was found. */
export class DecodeError extends Error {
  readonly path: string;
  constructor(path: string, message: string) {
    super(`${path.length > 0 ? `${path}: ` : ""}${message}`);
    this.name = "DecodeError";
    this.path = path;
  }
}

/** Threaded through a decode: the path segments, nesting depth and the
 * ancestor objects already entered (cycle guard). */
export interface DecodeContext {
  readonly path: readonly string[];
  readonly depth: number;
  readonly seen: Set<object>;
}

/** A strict decoder: returns the typed value or throws [`DecodeError`]. */
export type Decoder<T> = (raw: unknown, ctx: DecodeContext) => T;

export type DecodeResult<T> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: DecodeError };

function rootContext(): DecodeContext {
  return { path: [], depth: 0, seen: new Set<object>() };
}

function formatPath(path: readonly string[]): string {
  if (path.length === 0) return "$";
  let out = "$";
  for (const segment of path) {
    if (/^\d+$/.test(segment)) out += `[${segment}]`;
    else if (/^[A-Za-z_][A-Za-z0-9_-]*$/.test(segment)) out += `.${segment}`;
    else out += `[${JSON.stringify(segment)}]`;
  }
  return out;
}

function fail(ctx: DecodeContext, message: string): never {
  throw new DecodeError(formatPath(ctx.path), message);
}

function childContext(ctx: DecodeContext, key: string | number): DecodeContext {
  return { path: [...ctx.path, String(key)], depth: ctx.depth + 1, seen: ctx.seen };
}

function typeName(raw: unknown): string {
  if (raw === null) return "null";
  if (Array.isArray(raw)) return "array";
  if (typeof raw === "object") return "object";
  return typeof raw;
}

/** Maximum string-preview length (UTF-16 code units) embedded in an error. */
const DESCRIBE_STRING_PREVIEW = 48;

/**
 * Render an arbitrary runtime value as a short, side-effect-free tag for
 * decode error messages. Unlike template interpolation / `String(value)` /
 * `JSON.stringify(value)`, this NEVER invokes a user-defined
 * `toString`/`valueOf`/`toJSON` (which can throw a raw `TypeError` for
 * `JSON.parse('{"toString":null}')` or `Object.create(null)`) and NEVER
 * recurses into containers (which can overflow the call stack with a
 * `RangeError` on deeply nested arrays/objects). Primitives are rendered
 * exactly; strings get a length-capped, JSON-escaped preview; containers
 * get a type tag (and an array length, which is a plain integer access).
 */
export function describeValue(value: unknown): string {
  if (value === null) return "null";
  switch (typeof value) {
    case "undefined":
      return "undefined";
    case "boolean":
      return value ? "true" : "false";
    case "number":
      return Number.isNaN(value) ? "NaN" : String(value);
    case "bigint":
      return `${String(value)}n`;
    case "string": {
      const text = value as string;
      if (text.length <= DESCRIBE_STRING_PREVIEW) return JSON.stringify(text);
      const head = JSON.stringify(text.slice(0, DESCRIBE_STRING_PREVIEW));
      return `${head}…<+${text.length - DESCRIBE_STRING_PREVIEW} chars>`;
    }
    case "symbol":
      return "symbol";
    case "function":
      return "function";
    case "object":
      return Array.isArray(value)
        ? `array(length=${(value as readonly unknown[]).length})`
        : "object";
    default:
      return "unknown";
  }
}

/** Run `decoder` on `raw`; a thrown [`DecodeError`] propagates. */
export function decode<T>(decoder: Decoder<T>, raw: unknown): T {
  return decoder(raw, rootContext());
}

/** Run `decoder`, capturing the result instead of throwing. */
export function tryDecode<T>(decoder: Decoder<T>, raw: unknown): DecodeResult<T> {
  try {
    return { ok: true, value: decoder(raw, rootContext()) };
  } catch (error) {
    if (error instanceof DecodeError) return { ok: false, error };
    throw error;
  }
}

/** A fail-soft view of a decoder: any decode failure becomes `null`. */
export function decodeOrNull<T>(decoder: Decoder<T>): (raw: unknown) => T | null {
  return (raw) => {
    const result = tryDecode(decoder, raw);
    return result.ok ? result.value : null;
  };
}

/** A fail-soft view with an explicit fallback. */
export function decodeOrDefault<T>(decoder: Decoder<T>, fallback: T): (raw: unknown) => T {
  return (raw) => {
    const result = tryDecode(decoder, raw);
    return result.ok ? result.value : fallback;
  };
}

/** Whether `text` carries a wire-hygiene problem: a NUL byte or a lone
 * UTF-16 surrogate (a high surrogate not followed by a low one, or a low
 * surrogate without its high). Returns a reason, or `null` when clean. */
export function wireStringIssue(text: string): string | null {
  for (let i = 0; i < text.length; i += 1) {
    const unit = text.charCodeAt(i);
    if (unit === 0) return "contains a NUL byte";
    if (unit >= 0xd800 && unit <= 0xdbff) {
      // A high surrogate must be followed by a low surrogate. At the end of
      // the string `charCodeAt(i + 1)` is NaN, and the naive
      // `next < 0xdc00 || next > 0xdfff` test is false for NaN, so check the
      // bounds explicitly first (R2 trailing-surrogate fix).
      if (i + 1 >= text.length) return "contains a lone high surrogate";
      const next = text.charCodeAt(i + 1);
      if (next < 0xdc00 || next > 0xdfff) return "contains a lone high surrogate";
      i += 1; // skip the paired low surrogate
    } else if (unit >= 0xdc00 && unit <= 0xdfff) {
      return "contains a lone low surrogate";
    }
  }
  return null;
}

/** Decode a plain string (no wire checks). */
export const decodeString: Decoder<string> = (raw, ctx) => {
  if (typeof raw !== "string") fail(ctx, `expected string, got ${typeName(raw)}`);
  return raw;
};

/** Decode a wire string: rejects NUL bytes and lone surrogates, and optionally
 * caps the length (in UTF-16 code units, as the wire counts). */
export function decodeWireString(maxLength?: number): Decoder<string> {
  return (raw, ctx) => {
    if (typeof raw !== "string") fail(ctx, `expected string, got ${typeName(raw)}`);
    const issue = wireStringIssue(raw);
    if (issue) fail(ctx, `invalid wire string: ${issue}`);
    if (maxLength !== undefined && raw.length > maxLength) {
      fail(ctx, `string exceeds max length ${maxLength} (${raw.length})`);
    }
    return raw;
  };
}

/** Decode a finite number (rejects NaN and ±Infinity). */
export const decodeFiniteNumber: Decoder<number> = (raw, ctx) => {
  if (typeof raw !== "number" || !Number.isFinite(raw)) {
    fail(ctx, `expected finite number, got ${typeName(raw)}`);
  }
  return raw;
};

/** Decode a safe integer (`Number.isSafeInteger`): ids, counts and sequence
 * numbers must survive JSON round-trips exactly. */
export const decodeSafeInt: Decoder<number> = (raw, ctx) => {
  if (typeof raw !== "number" || !Number.isSafeInteger(raw)) {
    // describeValue is bounded and never calls a hostile toString.
    fail(ctx, `expected safe integer, got ${describeValue(raw)}`);
  }
  return raw;
};

/** Decode a boolean. */
export const decodeBoolean: Decoder<boolean> = (raw, ctx) => {
  if (typeof raw !== "boolean") fail(ctx, `expected boolean, got ${typeName(raw)}`);
  return raw;
};

/** Decode JSON `null`. */
export const decodeNull: Decoder<null> = (raw, ctx) => {
  if (raw !== null) fail(ctx, `expected null, got ${typeName(raw)}`);
  return null;
};

/** Assert a plain JSON object (non-null, non-array) and return it as a
 * record. Depth is checked at entry; cycle guarding is performed by the
 * traversing combinators ([`decodeShape`], [`decodeArray`]) that hold the
 * ancestor set while walking children. */
export const decodeRecord: Decoder<Record<string, unknown>> = (raw, ctx) => {
  if (raw === null || typeof raw !== "object" || Array.isArray(raw)) {
    fail(ctx, `expected object, got ${typeName(raw)}`);
  }
  if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);
  return raw as Record<string, unknown>;
};

/** Decode an array whose every element passes `item`. */
export function decodeArray<T>(item: Decoder<T>, options?: { maxLength?: number }): Decoder<T[]> {
  const maxLength = options?.maxLength;
  return (raw, ctx) => {
    if (!Array.isArray(raw)) fail(ctx, `expected array, got ${typeName(raw)}`);
    if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);
    if (ctx.seen.has(raw)) fail(ctx, "cyclic array reference");
    if (maxLength !== undefined && raw.length > maxLength) {
      fail(ctx, `array exceeds max length ${maxLength} (${raw.length})`);
    }
    ctx.seen.add(raw);
    try {
      const out: T[] = new Array(raw.length);
      for (let i = 0; i < raw.length; i += 1) {
        out[i] = item(raw[i], childContext(ctx, i));
      }
      return out;
    } finally {
      ctx.seen.delete(raw);
    }
  };
}

/** Accept `null` in place of `inner`'s value. */
export function decodeNullable<T>(inner: Decoder<T>): Decoder<T | null> {
  return (raw, ctx) => (raw === null ? null : inner(raw, ctx));
}

/** Accept `undefined` (an absent field) in place of `inner`'s value. */
export function decodeOptional<T>(inner: Decoder<T>): Decoder<T | undefined> {
  return (raw, ctx) => (raw === undefined ? undefined : inner(raw, ctx));
}

/** Decode one of a fixed set of literal values. */
export function decodeLiteral<const V extends string | number | boolean>(
  ...values: readonly V[]
): Decoder<V> {
  const allowed = new Set<unknown>(values);
  return (raw, ctx) => {
    if (!allowed.has(raw)) {
      fail(
        ctx,
        `expected one of ${values.map((v) => describeValue(v)).join(", ")}, got ${describeValue(raw)}`,
      );
    }
    return raw as V;
  };
}

type Decoded<S extends Record<string, Decoder<unknown>>> = {
  [K in keyof S]: S[K] extends Decoder<infer T> ? T : never;
};

/** Decode an object field by field against a shape spec. Every listed field
 * is required unless its decoder accepts `undefined` (use
 * [`decodeOptional`]). Unknown fields are ignored, as with the server's
 * forward-compatible answers. The shape holds the cycle guard for the
 * duration of its field walk. */
export function decodeShape<S extends Record<string, Decoder<unknown>>>(
  spec: S,
): Decoder<Decoded<S>> {
  const keys = Object.keys(spec);
  return (raw, ctx) => {
    if (raw === null || typeof raw !== "object" || Array.isArray(raw)) {
      fail(ctx, `expected object, got ${typeName(raw)}`);
    }
    if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);
    if (ctx.seen.has(raw)) fail(ctx, "cyclic object reference");
    ctx.seen.add(raw);
    try {
      const record = raw as Record<string, unknown>;
      // Define every output field as an own data property instead of assigning
      // `out[key] = ...`: a spec key literally named `"__proto__"` would hit
      // Object.prototype's `__proto__` setter and replace the result's
      // prototype with the decoded value (prototype pollution of the decoded
      // record). defineProperty installs a safe own key while keeping the
      // result an ordinary `Object.prototype` object, so deepEqual and the
      // rest of the framework see the usual prototype.
      const out: Record<string, unknown> = {};
      for (const key of keys) {
        const value = spec[key](record[key], childContext(ctx, key));
        Object.defineProperty(out, key, {
          value,
          enumerable: true,
          writable: true,
          configurable: true,
        });
      }
      return out as Decoded<S>;
    } finally {
      ctx.seen.delete(raw);
    }
  };
}

/** A tagged-union variant: the tag value and the decoder for the whole
 * variant object. */
export interface TaggedVariant<V> {
  readonly tag: string;
  readonly decode: Decoder<V>;
}

/** Decode a discriminated union: read `tagKey` as a wire string, select the
 * variant registered for that tag, and decode the whole object with it. An
 * unknown or missing tag fails closed with the allowed tags. */
export function decodeTaggedUnion<K extends string>(
  tagKey: K,
  variants: readonly TaggedVariant<unknown>[],
): Decoder<unknown> {
  const byTag = new Map<string, Decoder<unknown>>();
  for (const variant of variants) {
    if (byTag.has(variant.tag)) throw new Error(`decodeTaggedUnion: duplicate tag ${variant.tag}`);
    byTag.set(variant.tag, variant.decode);
  }
  const allowed = [...byTag.keys()];
  return (raw, ctx) => {
    const record = decodeRecord(raw, ctx);
    const tagRaw = record[tagKey];
    if (typeof tagRaw !== "string") {
      fail(childContext(ctx, tagKey), `expected string tag, got ${typeName(tagRaw)}`);
    }
    const issue = wireStringIssue(tagRaw);
    if (issue) fail(childContext(ctx, tagKey), `invalid wire tag: ${issue}`);
    const decoder = byTag.get(tagRaw);
    if (!decoder) {
      fail(childContext(ctx, tagKey), `unknown tag ${describeValue(tagRaw)}; expected one of ${allowed.join(", ")}`);
    }
    return decoder(raw, ctx);
  };
}

/** Convenience: decode a list of objects with a shared shape. */
export function decodeObjectList<S extends Record<string, Decoder<unknown>>>(
  spec: S,
  options?: { maxLength?: number },
): Decoder<Decoded<S>[]> {
  return decodeArray(decodeShape(spec), options);
}
