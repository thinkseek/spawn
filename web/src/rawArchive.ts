import { apiError, apiHeaders, getAuthEpoch, readApi, reportUnauthorizedStatus } from "./api.ts";
import { readList, readNumber, readObject, readOptionalTextAny, readText } from "./wire.ts";

export const fetchRecentSources = (signal: AbortSignal) =>
  readApi("/api/raw-sessions?recent=1", signal, (raw) =>
    readList(readObject(raw).sources).map((item) => {
      const row = readObject(item);
      return { node: readText(row.node), source: readText(row.source),
        streams: readNumber(row.streams), latest: readNumber(row.latest_ms) };
    }),
  );

export interface RawSessionBucket {
  key: string;
  sessions: number;
  segments: number;
  plain_bytes: number;
}

export interface RawSessionTotals {
  sessions: number;
  segments: number;
  plain_bytes: number;
  ciphertext_bytes: number;
  by_node: RawSessionBucket[];
  by_source: RawSessionBucket[];
  recipient_key_ids: string[];
}

export interface RawSessionSummary {
  node_name: string;
  source_kind: string;
  engine: string;
  artifact_kind: string;
  session_key: string;
  logical_path: string;
  generation: number;
  job_id: string | null;
  spawn_session_id: string | null;
  native_session_id: string | null;
  recipient_key_id: string;
  segment_count: number;
  plain_bytes: number;
  ciphertext_bytes: number;
  first_captured_at_ms: number;
  last_captured_at_ms: number;
}

export interface RawSessionSegment {
  id: number;
  byte_offset: number;
  plain_bytes: number;
  plain_sha256: string;
  ciphertext_bytes: number;
  ciphertext_sha256: string;
  recipient_key_id: string;
  ciphertext_url: string;
  plaintext_url: string;
}

export interface RawSessionsIndex {
  totals: RawSessionTotals;
  sessions: RawSessionSummary[];
  ciphertext_available: boolean;
  server_decrypt_key_ids: string[];
}

const readBucket = (raw: unknown): RawSessionBucket => {
  const o = readObject(raw);
  return {
    key: readText(o.key),
    sessions: readNumber(o.sessions),
    segments: readNumber(o.segments),
    plain_bytes: readNumber(o.plain_bytes),
  };
};

function normalizeIndex(raw: unknown): RawSessionsIndex {
  const r = readObject(raw);
  const t = readObject(r.totals);
  return {
    totals: {
      sessions: readNumber(t.sessions),
      segments: readNumber(t.segments),
      plain_bytes: readNumber(t.plain_bytes),
      ciphertext_bytes: readNumber(t.ciphertext_bytes),
      by_node: readList(t.by_node).map(readBucket),
      by_source: readList(t.by_source).map(readBucket),
      recipient_key_ids: readList(t.recipient_key_ids).map((v) => readText(v)).filter(Boolean),
    },
    sessions: readList(r.sessions).map((item) => {
      const o = readObject(item);
      return {
        node_name: readText(o.node_name),
        source_kind: readText(o.source_kind),
        engine: readText(o.engine),
        artifact_kind: readText(o.artifact_kind),
        session_key: readText(o.session_key),
        logical_path: readText(o.logical_path),
        generation: readNumber(o.generation),
        job_id: readOptionalTextAny(o.job_id),
        spawn_session_id: readOptionalTextAny(o.spawn_session_id),
        native_session_id: readOptionalTextAny(o.native_session_id),
        recipient_key_id: readText(o.recipient_key_id),
        segment_count: readNumber(o.segment_count),
        plain_bytes: readNumber(o.plain_bytes),
        ciphertext_bytes: readNumber(o.ciphertext_bytes),
        first_captured_at_ms: readNumber(o.first_captured_at_ms),
        last_captured_at_ms: readNumber(o.last_captured_at_ms),
      };
    }),
    ciphertext_available: Boolean(r.ciphertext_available),
    server_decrypt_key_ids: readList(r.server_decrypt_key_ids).map((v) => readText(v)).filter(Boolean),
  };
}

export function fetchRawSessionsIndex(
  filters: { node?: string | null; source?: string | null; query?: string; limit?: number },
  signal: AbortSignal,
): Promise<RawSessionsIndex> {
  const p = new URLSearchParams();
  if (filters.node) p.set("node", filters.node);
  if (filters.source) p.set("source", filters.source);
  if (filters.query?.trim()) p.set("q", filters.query.trim());
  if (filters.limit) p.set("limit", String(filters.limit));
  const qs = p.toString();
  return readApi(qs ? `/api/raw-sessions?${qs}` : "/api/raw-sessions", signal, normalizeIndex);
}

function normalizeSegments(raw: unknown): { segments: RawSessionSegment[]; ciphertext_available: boolean } {
  const r = readObject(raw);
  return {
    segments: readList(r.segments).map((item) => {
      const o = readObject(item);
      const id = readNumber(o.id);
      return {
        id, byte_offset: readNumber(o.byte_offset), plain_bytes: readNumber(o.plain_bytes),
        plain_sha256: readText(o.plain_sha256), ciphertext_bytes: readNumber(o.ciphertext_bytes),
        ciphertext_sha256: readText(o.ciphertext_sha256), recipient_key_id: readText(o.recipient_key_id),
        ciphertext_url: readText(o.ciphertext_url) || `/api/raw-sessions/segments/${id}/ciphertext`,
        plaintext_url: readText(o.plaintext_url) || `/api/raw-sessions/segments/${id}/plaintext`,
      };
    }),
    ciphertext_available: Boolean(r.ciphertext_available),
  };
}

export const fetchRawSessionSegments = (node: string, sessionKey: string, generation: number, signal: AbortSignal) =>
  readApi(
    `/api/raw-sessions?node=${encodeURIComponent(node)}&session_key=${encodeURIComponent(sessionKey)}&generation=${generation}`,
    signal,
    normalizeSegments,
  );

const SEGMENT_CIPHERTEXT_PATH_PREFIX = "/api/raw-sessions/segments/";

export function resolveSegmentCiphertextUrl(url: string): string {
  const origin =
    typeof window !== "undefined" && window.location?.origin && window.location.origin !== "null"
      ? window.location.origin
      : "http://localhost";
  let parsed: URL;
  try {
    parsed = new URL(url, origin);
  } catch {
    throw new Error("invalid archive segment URL");
  }
  if (
    parsed.origin !== origin ||
    !parsed.pathname.startsWith(SEGMENT_CIPHERTEXT_PATH_PREFIX) ||
    parsed.pathname.length <= SEGMENT_CIPHERTEXT_PATH_PREFIX.length
  ) {
    throw new Error("archive segment URL must stay same-origin under /api/raw-sessions/segments/");
  }
  return `${parsed.pathname}${parsed.search}`;
}

export async function fetchSegmentCiphertext(url: string, signal: AbortSignal): Promise<Uint8Array> {
  const safeUrl = resolveSegmentCiphertextUrl(url);
  const epoch = getAuthEpoch();
  const resp = await fetch(safeUrl, {
    credentials: "same-origin",
    headers: { ...apiHeaders(), Accept: "application/octet-stream" },
    signal,
  });
  if (!resp.ok) {
    if (!signal.aborted && getAuthEpoch() === epoch) reportUnauthorizedStatus(resp.status);
    throw apiError(resp.status, await resp.text().catch(() => ""), "read");
  }
  return new Uint8Array(await resp.arrayBuffer());
}

const KEY_STORAGE = "spawn.raw_archive_key_v1";
export const loadRememberedArchiveKey = (): string => {
  try { return typeof localStorage !== "undefined" ? (localStorage.getItem(KEY_STORAGE) ?? "") : ""; } catch { return ""; }
};
export const saveRememberedArchiveKey = (value: string | null): void => {
  try { if (typeof localStorage !== "undefined") { if (value) localStorage.setItem(KEY_STORAGE, value); else localStorage.removeItem(KEY_STORAGE); } } catch { /* ignore */ }
};

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 1024) return `${Math.max(0, Math.round(bytes))} B`;
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let v = bytes / 1024;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) {
    v /= 1024;
    i++;
  }
  return `${v.toFixed(v >= 100 ? 0 : v >= 10 ? 1 : 2)} ${units[i]}`;
}
