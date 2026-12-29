// Strict, composable runtime decoders (issue #389): fail-closed wire contracts,
// finite numbers, records, and depth cap.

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

const typeName = (raw: unknown): string =>
  raw === null ? "null" : Array.isArray(raw) ? "array" : typeof raw;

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

export const decodeFiniteNumber: Decoder<number> = (raw, ctx) =>
  typeof raw === "number" && Number.isFinite(raw)
    ? raw
    : fail(ctx, `expected finite number, got ${typeName(raw)}`);

const assertDepth = (ctx: DecodeContext) => {
  if (ctx.depth >= MAX_DECODE_DEPTH) fail(ctx, `nesting exceeds depth ${MAX_DECODE_DEPTH}`);
};

export const decodeRecord: Decoder<Record<string, unknown>> = (raw, ctx) => {
  if (raw === null || typeof raw !== "object" || Array.isArray(raw))
    fail(ctx, `expected object, got ${typeName(raw)}`);
  assertDepth(ctx);
  return raw as Record<string, unknown>;
};
