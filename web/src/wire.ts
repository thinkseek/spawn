// Shared fail-closed readers for JSON wire payloads.
//
// Every page normalizes answers from `spawn serve` with the same handful of
// moves: a value of the wrong type becomes a documented fallback instead of
// a crash. The readers below are the one definition of those moves; their
// names state which fallback each gives, so call sites staying close to the
// strict readers (`asObject` throws) is a deliberate choice.

export type JsonObject = Record<string, unknown>;

/** True only for a plain JSON object (not null, not an array). */
export function isRecord(value: unknown): value is JsonObject {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

/** The object, or `{}` when the value is not one. */
export function readObject(value: unknown): JsonObject {
  return isRecord(value) ? value : {};
}

/** The object, or `null` when the value is not one. */
export function readObjectOrNull(value: unknown): JsonObject | null {
  return isRecord(value) ? value : null;
}

/** The array, or `[]` when the value is not one. */
export function readList(value: unknown): unknown[] {
  return Array.isArray(value) ? value : [];
}

/** The string, or `fallback` when the value is not one. */
export function readText(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

/** The string, or `null`; an empty string is kept. */
export function readOptionalTextAny(value: unknown): string | null {
  return typeof value === "string" ? value : null;
}

/** A non-empty string, or `null`. */
export function readOptionalText(value: unknown): string | null {
  return typeof value === "string" && value !== "" ? value : null;
}

/** The finite number, or `fallback`. */
export function readNumber(value: unknown, fallback = 0): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback;
}

/** The finite number, or `null`. */
export function readOptionalNumber(value: unknown): number | null {
  return typeof value === "number" && Number.isFinite(value) ? value : null;
}

/** `true` only for the boolean `true`; every other value is `false`. */
export function readBool(value: unknown): boolean {
  return value === true;
}

/** The strings of an array, trimmed and without the empty ones. */
export function readStrings(value: unknown): string[] {
  return readList(value)
    .filter((item): item is string => typeof item === "string" && item.trim() !== "")
    .map((item) => item.trim());
}

/** The finite numbers of an array, without the others. */
export function readNumbers(value: unknown): number[] {
  return readList(value)
    .map((item) => readOptionalNumber(item))
    .filter((item): item is number => item !== null);
}
