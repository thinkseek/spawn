// Shared fail-closed readers and composable decoders for JSON wire payloads.

export type JsonObject = Record<string, unknown>;

export const isRecord = (value: unknown): value is JsonObject =>
  value !== null && typeof value === "object" && !Array.isArray(value);

export const readObject = (value: unknown): JsonObject => (isRecord(value) ? value : {});
export const readObjectOrNull = (value: unknown): JsonObject | null =>
  isRecord(value) ? value : null;
export const readList = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);
export const readText = (value: unknown, fallback = ""): string =>
  typeof value === "string" ? value : fallback;
export const readOptionalTextAny = (value: unknown): string | null =>
  typeof value === "string" ? value : null;
export const readOptionalText = (value: unknown): string | null =>
  typeof value === "string" && value !== "" ? value : null;
export const readTrimmedText = (value: unknown): string | null =>
  typeof value === "string" && value.trim() !== "" ? value.trim() : null;
export const readNumber = (value: unknown, fallback = 0): number =>
  typeof value === "number" && Number.isFinite(value) ? value : fallback;
export const readOptionalNumber = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;
export const readOptNonNeg = (value: unknown): number | null => {
  const n = readOptionalNumber(value);
  return n !== null && n >= 0 ? n : null;
};
export const readNonNeg = (value: unknown, fallback = 0): number =>
  readOptNonNeg(value) ?? fallback;
export const readNonNegInt = (value: unknown, fallback = 0): number => {
  const n = readOptNonNeg(value);
  return n !== null ? Math.trunc(n) : fallback;
};
const readOptNonNegInt = (value: unknown): number | null => {
  const n = readOptionalNumber(value);
  return n === null ? null : Math.max(0, Math.trunc(n));
};
export const readBool = (value: unknown): boolean => value === true;

export const readStrings = (value: unknown): string[] =>
  readList(value)
    .filter((item): item is string => typeof item === "string" && item.trim() !== "")
    .map((item) => item.trim());

const readRawStrings = (value: unknown): string[] =>
  readList(value).filter((item): item is string => typeof item === "string");

const readNumbers = (value: unknown): number[] =>
  readList(value)
    .map(readOptionalNumber)
    .filter((item): item is number => item !== null);

export function readNumRecord(value: unknown): Record<string, number> {
  const out: Record<string, number> = {};
  for (const [k, v] of Object.entries(readObject(value))) {
    if (typeof v === "number" && Number.isFinite(v)) out[k] = v;
  }
  return out;
}

function readStrListRecord(value: unknown): Record<string, string[]> {
  const out: Record<string, string[]> = {};
  for (const [k, v] of Object.entries(readObject(value))) out[k] = readRawStrings(v);
  return out;
}

export function readEnum<T extends string>(
  value: unknown,
  allowed: readonly T[],
  fallback: T,
): T {
  return typeof value === "string" && (allowed as readonly string[]).includes(value)
    ? (value as T)
    : fallback;
}

export function readEnumOrNull<T extends string>(
  value: unknown,
  allowed: readonly T[],
): T | null {
  return typeof value === "string" && (allowed as readonly string[]).includes(value)
    ? (value as T)
    : null;
}

export function readMapped<T>(value: unknown, read: (item: unknown) => T | null): T[] {
  const out: T[] = [];
  for (const item of readList(value)) {
    const parsed = read(item);
    if (parsed !== null) out.push(parsed);
  }
  return out;
}

export type Decoder<T> = (value: unknown) => T;
type FieldCode = "s" | "s?" | "s!?" | "n" | "n?" | "b" | "b?" | "s[]" | "n[]";
type FieldSpec = FieldCode | "s~?" | "n+" | "i+" | "i+?" | "s[]!" | "rec<n>" | "rec<s[]>" | Decoder<any>;

type FieldType<C extends FieldCode> = C extends "s"
  ? string
  : C extends "s?" | "s!?"
    ? string | null
    : C extends "n"
      ? number
      : C extends "n?"
        ? number | null
        : C extends "b"
          ? boolean
          : C extends "b?"
            ? boolean | null
            : C extends "s[]"
              ? string[]
              : number[];

type FieldValue<F extends FieldSpec> = F extends Decoder<infer T>
  ? T
  : F extends FieldCode
    ? FieldType<F>
    : F extends "s~?"
      ? string | null
      : F extends "n+" | "i+"
        ? number
        : F extends "i+?"
          ? number | null
          : F extends "s[]!"
            ? string[]
            : F extends "rec<n>"
              ? Record<string, number>
              : F extends "rec<s[]>"
                ? Record<string, string[]>
                : never;

export type Decoded<S extends Record<string, FieldSpec>> = {
  -readonly [K in keyof S]: FieldValue<S[K]>;
};

const FIELD_READERS: Record<Exclude<FieldSpec, Decoder<any>>, (v: unknown) => unknown> = {
  s: readText,
  "s?": readOptionalText,
  "s!?": readOptionalTextAny,
  "s~?": readTrimmedText,
  n: readNumber,
  "n?": readOptionalNumber,
  "n+": readNonNeg,
  "i+": readNonNegInt,
  "i+?": readOptNonNegInt,
  b: readBool,
  "b?": (v) => (typeof v === "boolean" ? v : null),
  "s[]": readStrings,
  "s[]!": readRawStrings,
  "n[]": readNumbers,
  "rec<n>": readNumRecord,
  "rec<s[]>": readStrListRecord,
};

function readFields<const S extends Record<string, FieldSpec>>(value: unknown, spec: S): Decoded<S> {
  const o = readObject(value);
  const out: Record<string, unknown> = {};
  for (const [k, f] of Object.entries(spec)) {
    out[k] = typeof f === "function" ? f(o[k]) : FIELD_READERS[f](o[k]);
  }
  return out as Decoded<S>;
}

export const wObj =
  <const S extends Record<string, FieldSpec>>(spec: S): Decoder<Decoded<S>> =>
  (value) =>
    readFields(value, spec);

export const wOptObj =
  <const S extends Record<string, FieldSpec>>(spec: S): Decoder<Decoded<S> | null> =>
  (value) =>
    isRecord(value) ? readFields(value, spec) : null;

export const wOpt =
  <T>(read: Decoder<T>): Decoder<T | null> =>
  (value) =>
    value == null ? null : read(value);

export const wList =
  <T>(item: Decoder<T>): Decoder<T[]> =>
  (value) =>
    readList(value).map(item);

export const wMapList =
  <T>(item: Decoder<T | null>): Decoder<T[]> =>
  (value) =>
    readMapped(value, item);

export const wEnum =
  <const T extends readonly string[]>(allowed: T, fallback: T[number]): Decoder<T[number]> =>
  (value) =>
    readEnum(value, allowed, fallback);

export const wOptEnum =
  <const T extends readonly string[]>(allowed: T): Decoder<T[number] | null> =>
  (value) =>
    readEnumOrNull(value, allowed);

export const wStr =
  (fallback: string): Decoder<string> =>
  (value) =>
    readText(value, fallback);

export const wNum =
  (fallback: number): Decoder<number> =>
  (value) =>
    readNumber(value, fallback);

export const wBool =
  (fallback: boolean): Decoder<boolean> =>
  (value) =>
    fallback ? value !== false : value === true;

type StrictErrorFactory = (path: string, expected: string) => Error;
type StrictDecoder<T> = (value: unknown, path: string) => T;
type StrictFieldSpec = FieldCode | StrictDecoder<any>;
type StrictFieldValue<F extends StrictFieldSpec> = F extends StrictDecoder<infer T>
  ? T
  : F extends FieldCode
    ? FieldType<F>
    : never;
type StrictDecoded<S extends Record<string, StrictFieldSpec>> = {
  -readonly [K in keyof S]: StrictFieldValue<S[K]>;
};

const defaultStrictError: StrictErrorFactory = (path, expected) =>
  new Error(`expected ${expected} at ${path}`);

export interface StrictReader {
  readonly o: JsonObject;
  readonly path: string;
  str(key: string): string;
  optStr(key: string): string | null;
  num(key: string): number;
  optNum(key: string): number | null;
  bool(key: string): boolean;
  optBool(key: string): boolean | null;
  oneOf<T extends string>(key: string, allowed: readonly T[]): T;
  strs(key: string): string[];
  nums(key: string): number[];
  arr<T>(key: string, parse: (item: unknown, path: string) => T, fallback?: unknown[]): T[];
  obj(key: string): StrictReader;
  opt<T>(key: string, parse: (item: unknown, path: string) => T): T | null;
  nullable<T>(key: string, parse: (item: unknown, path: string) => T): T | null;
  fields<const S extends Record<string, StrictFieldSpec>>(spec: S): StrictDecoded<S>;
}

export function strictReader(
  value: unknown,
  path: string,
  fail: StrictErrorFactory = defaultStrictError,
): StrictReader {
  if (!isRecord(value)) throw fail(path, "an object");
  const o = value;
  const sub = (key: string) => `${path}.${key}`;
  const reqStr = (v: unknown, p: string): string => {
    if (typeof v !== "string") throw fail(p, "a string");
    return v;
  };
  const reqNum = (v: unknown, p: string): number => {
    if (typeof v !== "number" || !Number.isFinite(v)) throw fail(p, "a number");
    return v;
  };
  const reqBool = (v: unknown, p: string): boolean => {
    if (typeof v !== "boolean") throw fail(p, "a boolean");
    return v;
  };
  const reqArr = (v: unknown, p: string): unknown[] => {
    if (!Array.isArray(v)) throw fail(p, "an array");
    return v;
  };
  const reader: StrictReader = {
    o,
    path,
    str: (k) => reqStr(o[k], sub(k)),
    optStr: (k) => (o[k] == null ? null : reqStr(o[k], sub(k))),
    num: (k) => reqNum(o[k], sub(k)),
    optNum: (k) => (o[k] == null ? null : reqNum(o[k], sub(k))),
    bool: (k) => reqBool(o[k], sub(k)),
    optBool: (k) => (o[k] == null ? null : reqBool(o[k], sub(k))),
    oneOf: <T extends string>(k: string, allowed: readonly T[]): T => {
      const v = o[k];
      if (typeof v !== "string" || !(allowed as readonly string[]).includes(v)) {
        throw fail(sub(k), `one of ${allowed.join(" | ")}`);
      }
      return v as T;
    },
    strs: (k) => reqArr(o[k], sub(k)).map((e, i) => reqStr(e, `${sub(k)}[${i}]`)),
    nums: (k) => reqArr(o[k], sub(k)).map((e, i) => reqNum(e, `${sub(k)}[${i}]`)),
    arr: <T>(k: string, parse: (item: unknown, p: string) => T, fallback?: unknown[]): T[] => {
      const raw = fallback !== undefined && o[k] === undefined ? fallback : o[k];
      return reqArr(raw, sub(k)).map((e, i) => parse(e, `${sub(k)}[${i}]`));
    },
    obj: (k) => strictReader(o[k], sub(k), fail),
    opt: <T>(k: string, parse: (item: unknown, p: string) => T): T | null =>
      o[k] == null ? null : parse(o[k], sub(k)),
    nullable: <T>(k: string, parse: (item: unknown, p: string) => T): T | null =>
      o[k] === null ? null : parse(o[k], sub(k)),
    fields: <const S extends Record<string, StrictFieldSpec>>(spec: S): StrictDecoded<S> => {
      const out: Record<string, unknown> = {};
      for (const [k, code] of Object.entries(spec)) {
        if (typeof code === "function") out[k] = code(o[k], sub(k));
        else if (code === "s") out[k] = reader.str(k);
        else if (code === "s?" || code === "s!?") out[k] = reader.optStr(k);
        else if (code === "n") out[k] = reader.num(k);
        else if (code === "n?") out[k] = reader.optNum(k);
        else if (code === "b") out[k] = reader.bool(k);
        else if (code === "b?") out[k] = reader.optBool(k);
        else if (code === "s[]") out[k] = reader.strs(k);
        else out[k] = reader.nums(k);
      }
      return out as StrictDecoded<S>;
    },
  };
  return reader;
}

export function strictSchema(fail: StrictErrorFactory = defaultStrictError) {
  const reader = (v: unknown, p: string) => strictReader(v, p, fail);
  const oneOf =
    <const T extends readonly string[]>(allowed: T): StrictDecoder<T[number]> =>
    (v, p) => {
      if (typeof v !== "string" || !(allowed as readonly string[]).includes(v)) {
        throw fail(p, `one of ${allowed.join(" | ")}`);
      }
      return v as T[number];
    };
  const arr =
    <T>(parse: StrictDecoder<T>): StrictDecoder<T[]> =>
    (v, p) => {
      if (!Array.isArray(v)) throw fail(p, "an array");
      return v.map((e, i) => parse(e, `${p}[${i}]`));
    };
  const obj =
    <const S extends Record<string, StrictFieldSpec>>(spec: S): StrictDecoder<StrictDecoded<S>> =>
    (v, p) =>
      reader(v, p).fields(spec);
  const opt =
    <T>(parse: StrictDecoder<T>): StrictDecoder<T | null> =>
    (v, p) =>
      v == null ? null : parse(v, p);
  const nullable =
    <T>(parse: StrictDecoder<T>): StrictDecoder<T | null> =>
    (v, p) =>
      v === null ? null : parse(v, p);
  return { reader, oneOf, arr, obj, opt, nullable };
}
