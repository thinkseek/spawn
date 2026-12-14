// Strict, composable runtime decoders (issue #389): fail-closed wire contracts,
// safe integers, finite numbers, wire string hygiene, depth cap, and cycle guards.

export const MAX_DECODE_DEPTH = 128;

export class DecodeError extends Error {
  readonly path: string;
  constructor(path: string, message: string) {
    super(`${path.length > 0 ? `${path}: ` : ""}${message}`);
    this.name = "DecodeError";
    this.path = path;
  }
}

export interface DecodeContext {
  readonly path: readonly string[];
  readonly depth: number;
  readonly seen: Set<object>;
}

export type Decoder<T> = (raw: unknown, ctx: DecodeContext) => T;
export type DecodeResult<T> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly error: DecodeError };

const rootContext = (): DecodeContext => ({ path: [], depth: 0, seen: new Set<object>() });

function formatPath(path: readonly string[]): string {
  if (path.length === 0) return "$";
  let out = "$";
  for (const seg of path) {
    if (/^\d+$/.test(seg)) out += `[${seg}]`;
    else if (/^[A-Za-z_][A-Za-z0-9_-]*$/.test(seg)) out += `.${seg}`;
    else out += `[${JSON.stringify(seg)}]`;
  }
  return out;
}

function fail(ctx: DecodeContext, message: string): never {
  throw new DecodeError(formatPath(ctx.path), message);
}
const childContext = (ctx: DecodeContext, key: string | number): DecodeContext => ({
  path: [...ctx.path, String(key)],
  depth: ctx.depth + 1,
  seen: ctx.seen,
});
const typeName = (raw: unknown): string =>
  raw === null ? "null" : Array.isArray(raw) ? "array" : typeof raw;

const DESCRIBE_STRING_PREVIEW = 48;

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
    case "string":
      return value.length <= DESCRIBE_STRING_PREVIEW
        ? JSON.stringify(value)
        : `${JSON.stringify(value.slice(0, DESCRIBE_STRING_PREVIEW))}…<+${value.length - DESCRIBE_STRING_PREVIEW} chars>`;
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

export const decode = <T>(decoder: Decoder<T>, raw: unknown): T => decoder(raw, rootContext());

export function tryDecode<T>(decoder: Decoder<T>, raw: unknown): DecodeResult<T> {
  try {
    return { ok: true, value: decoder(raw, rootContext()) };
  } catch (error) {
    if (error instanceof DecodeError) return { ok: false, error };
    throw error;
  }
}

export const decodeOrNull =
  <T>(decoder: Decoder<T>): ((raw: unknown) => T | null) =>
  (raw) => {
    const r = tryDecode(decoder, raw);
    return r.ok ? r.value : null;
  };

export const decodeOrDefault =
  <T>(decoder: Decoder<T>, fallback: T): ((raw: unknown) => T) =>
  (raw) => {
    const r = tryDecode(decoder, raw);
    return r.ok ? r.value : fallback;
  };

export function wireStringIssue(text: string): string | null {
  for (let i = 0; i < text.length; i += 1) {
    const unit = text.charCodeAt(i);
    if (unit === 0) return "contains a NUL byte";
    if (unit >= 0xd800 && unit <= 0xdbff) {
      if (i + 1 >= text.length) return "contains a lone high surrogate";
      const next = text.charCodeAt(i + 1);
      if (next < 0xdc00 || next > 0xdfff) return "contains a lone high surrogate";
      i += 1;
    } else if (unit >= 0xdc00 && unit <= 0xdfff) return "contains a lone low surrogate";
  }
  return null;
}

export const decodeString: Decoder<string> = (raw, ctx) =>
  typeof raw === "string" ? raw : fail(ctx, `expected string, got ${typeName(raw)}`);

export function decodeWireString(maxLength?: number): Decoder<string> {
  return (raw, ctx) => {
    const text = decodeString(raw, ctx);
    const issue = wireStringIssue(text);
    if (issue) fail(ctx, `invalid wire string: ${issue}`);
    if (maxLength !== undefined && text.length > maxLength)
      fail(ctx, `string exceeds max length ${maxLength} (${text.length})`);
    return text;
  };
}

export const decodeFiniteNumber: Decoder<number> = (raw, ctx) =>
  typeof raw === "number" && Number.isFinite(raw)
    ? raw
    : fail(ctx, `expected finite number, got ${typeName(raw)}`);

export const decodeSafeInt: Decoder<number> = (raw, ctx) =>
  typeof raw === "number" && Number.isSafeInteger(raw)
    ? raw
    : fail(ctx, `expected safe integer, got ${describeValue(raw)}`);

export const decodeBoolean: Decoder<boolean> = (raw, ctx) =>
  typeof raw === "boolean" ? raw : fail(ctx, `expected boolean, got ${typeName(raw)}`);

export const decodeNull: Decoder<null> = (raw, ctx) =>
  raw === null ? null : fail(ctx, `expected null, got ${typeName(raw)}`);

const assertDepth = (ctx: DecodeContext) => {
  if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);
};

export const decodeRecord: Decoder<Record<string, unknown>> = (raw, ctx) => {
  if (raw === null || typeof raw !== "object" || Array.isArray(raw))
    fail(ctx, `expected object, got ${typeName(raw)}`);
  assertDepth(ctx);
  return raw as Record<string, unknown>;
};

export function decodeArray<T>(item: Decoder<T>, options?: { maxLength?: number }): Decoder<T[]> {
  const maxLength = options?.maxLength;
  return (raw, ctx) => {
    if (!Array.isArray(raw)) fail(ctx, `expected array, got ${typeName(raw)}`);
    assertDepth(ctx);
    if (ctx.seen.has(raw)) fail(ctx, "cyclic array reference");
    if (maxLength !== undefined && raw.length > maxLength)
      fail(ctx, `array exceeds max length ${maxLength} (${raw.length})`);
    ctx.seen.add(raw);
    try {
      return raw.map((el, i) => item(el, childContext(ctx, i)));
    } finally {
      ctx.seen.delete(raw);
    }
  };
}

export const decodeNullable =
  <T>(inner: Decoder<T>): Decoder<T | null> =>
  (raw, ctx) =>
    raw === null ? null : inner(raw, ctx);

export const decodeOptional =
  <T>(inner: Decoder<T>): Decoder<T | undefined> =>
  (raw, ctx) =>
    raw === undefined ? undefined : inner(raw, ctx);

export function decodeLiteral<const V extends string | number | boolean>(
  ...values: readonly V[]
): Decoder<V> {
  const allowed = new Set<unknown>(values);
  return (raw, ctx) =>
    allowed.has(raw)
      ? (raw as V)
      : fail(
          ctx,
          `expected one of ${values.map(describeValue).join(", ")}, got ${describeValue(raw)}`,
        );
}

type Decoded<S extends Record<string, Decoder<unknown>>> = {
  [K in keyof S]: S[K] extends Decoder<infer T> ? T : never;
};

export function decodeShape<S extends Record<string, Decoder<unknown>>>(
  spec: S,
): Decoder<Decoded<S>> {
  const keys = Object.keys(spec);
  return (raw, ctx) => {
    const record = decodeRecord(raw, ctx);
    if (ctx.seen.has(record)) fail(ctx, "cyclic object reference");
    ctx.seen.add(record);
    try {
      const out: Record<string, unknown> = {};
      for (const key of keys) {
        Object.defineProperty(out, key, {
          value: spec[key](record[key], childContext(ctx, key)),
          enumerable: true,
          writable: true,
          configurable: true,
        });
      }
      return out as Decoded<S>;
    } finally {
      ctx.seen.delete(record);
    }
  };
}

export interface TaggedVariant<V> {
  readonly tag: string;
  readonly decode: Decoder<V>;
}

export function decodeTaggedUnion<K extends string>(
  tagKey: K,
  variants: readonly TaggedVariant<unknown>[],
): Decoder<unknown> {
  const byTag = new Map<string, Decoder<unknown>>();
  for (const v of variants) {
    if (byTag.has(v.tag)) throw new Error(`decodeTaggedUnion: duplicate tag ${v.tag}`);
    byTag.set(v.tag, v.decode);
  }
  const allowed = [...byTag.keys()];
  return (raw, ctx) => {
    const record = decodeRecord(raw, ctx);
    const tagCtx = childContext(ctx, tagKey);
    const tagRaw = record[tagKey];
    if (typeof tagRaw !== "string")
      fail(tagCtx, `expected string tag, got ${typeName(tagRaw)}`);
    const issue = wireStringIssue(tagRaw);
    if (issue) fail(tagCtx, `invalid wire tag: ${issue}`);
    const decoder = byTag.get(tagRaw);
    if (!decoder)
      fail(tagCtx, `unknown tag ${describeValue(tagRaw)}; expected one of ${allowed.join(", ")}`);
    return decoder(raw, ctx);
  };
}

export const decodeObjectList = <S extends Record<string, Decoder<unknown>>>(
  spec: S,
  options?: { maxLength?: number },
): Decoder<Decoded<S>[]> => decodeArray(decodeShape(spec), options);
