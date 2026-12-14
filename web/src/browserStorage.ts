export type KeyValueStore = Pick<Storage, "getItem" | "setItem"> &
  Partial<Pick<Storage, "removeItem">>;

export function browserStorage(): Storage | null {
  try {
    return typeof window === "undefined" ? null : window.localStorage;
  } catch {
    return null;
  }
}

export function preferredDraftStorage(): KeyValueStore | null {
  if (typeof window === "undefined") return null;
  for (const kind of ["localStorage", "sessionStorage"] as const) {
    try {
      if (window[kind]) return window[kind];
    } catch {
      // Blocked in privacy mode or sandboxed frame.
    }
  }
  return null;
}

export function removeStoredText(store: KeyValueStore | null, key: string): boolean {
  if (store === null) return false;
  try {
    if (typeof store.removeItem === "function") store.removeItem(key);
    else store.setItem(key, "");
    return true;
  } catch {
    return false;
  }
}

export function readStoredText(store: KeyValueStore | null, key: string): string | null {
  try {
    return store?.getItem(key) ?? null;
  } catch {
    return null;
  }
}

export function writeStoredText(store: KeyValueStore | null, key: string, value: string): boolean {
  try {
    store?.setItem(key, value);
    return store != null;
  } catch {
    return false;
  }
}

export function readStoredJson(store: KeyValueStore | null, key: string, fallback: unknown = null): unknown {
  const raw = readStoredText(store, key);
  if (raw === null) return fallback;
  try {
    return JSON.parse(raw) as unknown;
  } catch {
    return fallback;
  }
}

export function writeStoredJson(store: KeyValueStore | null, key: string, value: unknown): boolean {
  try {
    return writeStoredText(store, key, JSON.stringify(value));
  } catch {
    return false;
  }
}
