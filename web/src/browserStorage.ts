// The page's `localStorage`, read and written without ever throwing: a
// private window, a blocked or full store, or no `window` at all (`node
// --test`) reads as nothing stored, and a failed write keeps the value for
// this page only. Zero imports, so pure modules and their tests load it.

/** The get/set/remove surface of `Storage` the helpers need (a test passes a fake). */
export type KeyValueStore = Pick<Storage, "getItem" | "setItem"> &
  Partial<Pick<Storage, "removeItem">>;

/** This page's `localStorage`, or null where there is none or it is blocked. */
export function browserStorage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

/** Prefer `localStorage` (survives reloads and syncs across tabs), falling back
 * to `sessionStorage` when `localStorage` is unavailable or blocked. */
export function preferredDraftStorage(): KeyValueStore | null {
  if (typeof window === "undefined") return null;
  try {
    if (window.localStorage) return window.localStorage;
  } catch {
    // Blocked (privacy mode / sandboxed frame): try sessionStorage next.
  }
  try {
    if (window.sessionStorage) return window.sessionStorage;
  } catch {
    // Both blocked: caller falls back to memory and surfaces a warning.
  }
  return null;
}

/** Remove `key` from `store` (or overwrite with "" on minimal fakes); false when blocked. */
export function removeStoredText(store: KeyValueStore | null, key: string): boolean {
  if (store === null) return false;
  try {
    if (typeof store.removeItem === "function") {
      store.removeItem(key);
    } else {
      store.setItem(key, "");
    }
    return true;
  } catch {
    return false;
  }
}

/** The string under `key`, or null: absent, no store, or a read that throws. */
export function readStoredText(store: KeyValueStore | null, key: string): string | null {
  try {
    return store?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

/** Store `value` under `key`; false when there is no store or it refuses. */
export function writeStoredText(store: KeyValueStore | null, key: string, value: string): boolean {
  try {
    store?.setItem(key, value);
    return store != null;
  } catch {
    return false;
  }
}

/** The JSON under `key`, or `fallback` when absent, unreadable or not JSON. */
export function readStoredJson(store: KeyValueStore | null, key: string, fallback: unknown = null): unknown {
  const raw = readStoredText(store, key);
  if (raw === null) return fallback;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return fallback;
  }
}

/** Store `value` as JSON under `key`; false when it could not be kept. */
export function writeStoredJson(store: KeyValueStore | null, key: string, value: unknown): boolean {
  let raw: string;
  try {
    raw = JSON.stringify(value);
  } catch {
    return false;
  }
  return writeStoredText(store, key, raw);
}
