// Browser localStorage/sessionStorage persistence for read-only dashboard snapshots and ETags.
import { isRecord, readOptionalNumber, readOptionalText } from "./wire.ts";

export function scopeHash(input: string): string {
  let h1 = 0x811c9dc5;
  let h2 = 0x050c5d1f;
  for (let i = 0; i < input.length; i += 1) {
    const code = input.charCodeAt(i);
    h1 = Math.imul(h1 ^ code, 0x01000193);
    h2 = Math.imul(h2 ^ ((code + i) & 0xffff), 0x01000193);
  }
  return `${(h1 >>> 0).toString(16).padStart(8, "0")}${(h2 >>> 0).toString(16).padStart(8, "0")}`;
}

export const SNAPSHOT_PREFIX = "spawn.snap.v1:";
export const SNAPSHOT_PATHS: ReadonlyArray<string> = [
  "/api/home",
  "/api/overview",
  "/api/fleet",
  "/api/hardware?window=24h",
  "/api/agents",
  "/api/nodes",
  "/api/missions",
  "/api/missions?summary=1",
  "/api/attention",
  "/api/alerts",
  "/api/alerts?active=1",
  "/api/approvals",
  "/api/features",
  "/api/objectives",
  "/api/cost?window=24h",
  "/api/cost?window=7d",
  "/api/scorecard?since=7d",
  "/api/core-lines",
  "/api/grading",
];
export const MAX_ENTRY_CHARS = 900_000;
export const MAX_SNAPSHOT_AGE_MS = 24 * 60 * 60_000;

export interface SnapshotEntry {
  url: string;
  etag: string;
  raw: unknown;
  savedAtMs: number;
}

export interface SnapshotStorageLike {
  readonly length: number;
  key(index: number): string | null;
  getItem(key: string): string | null;
  setItem(key: string, value: string): void;
  removeItem(key: string): void;
}

const SNAPSHOT_ALLOWED = new Set<string>(SNAPSHOT_PATHS);

export function snapshotStorage(): SnapshotStorageLike | null {
  if (typeof window === "undefined") return null;
  for (const pick of [() => window.localStorage, () => window.sessionStorage]) {
    try {
      const storage = pick();
      if (storage) return storage;
    } catch {
      /* privacy mode or sandboxed frame */
    }
  }
  return null;
}

export const isSnapshotAllowed = (url: string): boolean => SNAPSHOT_ALLOWED.has(url);

export const tokenScope = (token: string | null): string =>
  scopeHash(token === null ? "open" : `tok:${token}`);

const storageKey = (scope: string, url: string): string => `${SNAPSHOT_PREFIX}${scope}:${url}`;

const tryRemove = (storage: SnapshotStorageLike, key: string) => {
  try {
    storage.removeItem(key);
  } catch {
    /* ignore storage deletion errors */
  }
};

function listSnapshotKeys(storage: SnapshotStorageLike): string[] {
  const keys: string[] = [];
  for (let i = 0; i < storage.length; i += 1) {
    const k = storage.key(i);
    if (k?.startsWith(SNAPSHOT_PREFIX)) keys.push(k);
  }
  return keys;
}

export function loadSnapshots(
  storage: SnapshotStorageLike | null | undefined,
  scope: string,
  now = Date.now(),
): SnapshotEntry[] {
  if (!storage) return [];
  const prefixForScope = `${SNAPSHOT_PREFIX}${scope}:`;
  const loaded: SnapshotEntry[] = [];
  let keys: string[];
  try {
    keys = listSnapshotKeys(storage);
  } catch {
    return [];
  }
  for (const key of keys) {
    if (!key.startsWith(prefixForScope)) {
      tryRemove(storage, key);
      continue;
    }
    try {
      const rawText = storage.getItem(key);
      const parsed: unknown = rawText ? JSON.parse(rawText) : null;
      if (!isRecord(parsed)) {
        tryRemove(storage, key);
        continue;
      }
      const url = typeof parsed.url === "string" ? parsed.url : null;
      const etag = readOptionalText(parsed.etag);
      const savedAtMs = readOptionalNumber(parsed.savedAtMs);
      const age = savedAtMs === null ? Infinity : now - savedAtMs;
      if (
        url === null ||
        !isSnapshotAllowed(url) ||
        etag === null ||
        !("raw" in parsed) ||
        age > MAX_SNAPSHOT_AGE_MS ||
        age < -60_000
      ) {
        tryRemove(storage, key);
        continue;
      }
      loaded.push({ url, etag, raw: parsed.raw, savedAtMs: savedAtMs as number });
    } catch {
      tryRemove(storage, key);
    }
  }
  return loaded;
}

export function saveSnapshot(
  storage: SnapshotStorageLike | null | undefined,
  scope: string,
  url: string,
  etag: string,
  raw: unknown,
  now = Date.now(),
): boolean {
  if (!storage || !isSnapshotAllowed(url) || !etag) return false;
  try {
    const serialized = JSON.stringify({ url, etag, raw, savedAtMs: now });
    if (serialized.length > MAX_ENTRY_CHARS) return false;
    storage.setItem(storageKey(scope, url), serialized);
    return true;
  } catch {
    return false;
  }
}

export function removeSnapshot(
  storage: SnapshotStorageLike | null | undefined,
  scope: string,
  url: string,
): void {
  if (storage && isSnapshotAllowed(url)) tryRemove(storage, storageKey(scope, url));
}

export function clearSnapshots(storage: SnapshotStorageLike | null | undefined): void {
  if (!storage) return;
  try {
    for (const key of listSnapshotKeys(storage)) tryRemove(storage, key);
  } catch {
    /* ignore storage enumeration errors */
  }
}
