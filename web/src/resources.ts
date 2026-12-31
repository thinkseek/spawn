import { decodeFiniteNumber, decodeOrNull, decodeRecord } from "./framework/decoders.ts";
import { missionName } from "./ordering.ts";
import {
  readMapped,
  readNonNeg,
  readOptNonNeg as optNonNeg,
  readTrimmedText as trimStr,
  wObj,
  wOptObj,
} from "./wire.ts";

const obj = decodeOrNull(decodeRecord);
const optNum = decodeOrNull(decodeFiniteNumber);

export const MEMORY_WARN_BYTES = 4 * 1024 ** 3;
const MB = 1024 ** 2;
const WORKSPACE_BREAKDOWN_MAX_ENTRIES = 32;

export function normalizeMemory(value: unknown) {
  const r = obj(value);
  if (!r) return null;
  const warn = optNum(r.warn_bytes);
  return {
    available_bytes: optNum(r.available_bytes),
    total_bytes: optNum(r.total_bytes),
    warn_bytes: warn !== null && warn > 0 ? warn : MEMORY_WARN_BYTES,
  };
}

const readGateRoomFields = wObj({
  task: "n?",
  since_ms: "n?",
  last_ms: "n?",
  waits: "n",
  escalated: "b",
});
export function normalizeGateRoom(value: unknown) {
  if (!Array.isArray(value)) return null;
  return readMapped(value, (entry) => {
    const r = obj(entry);
    const mission = r ? optNum(r.mission) : null;
    if (!r || mission === null) return null;
    return {
      mission,
      name: missionName({ id: mission, text: typeof r.text === "string" ? r.text : null }),
      ...readGateRoomFields(r),
    };
  });
}

const place = (value: unknown) => {
  const r = obj(value);
  const bytes = r ? optNum(r.bytes) : null;
  return !r || bytes === null
    ? null
    : { path: typeof r.path === "string" ? r.path : "", bytes, files: optNum(r.files) };
};

function normalizeWorkspaceBreakdown(value: unknown) {
  const r = obj(value);
  if (!r) return null;
  const hasWs = Array.isArray(r.workspaces);
  if (optNonNeg(r.workspace_count) === null && optNonNeg(r.total_bytes) === null && !hasWs) {
    return null;
  }
  const workspaces = readMapped(hasWs ? r.workspaces : [], (entry) => {
    const row = obj(entry);
    const name = typeof row?.name === "string" ? row.name.trim() : "";
    if (!row || !name) return null;
    const repo_bytes = readNonNeg(row.repo_bytes);
    const git_bytes = readNonNeg(row.git_bytes);
    const build_cache_bytes = readNonNeg(row.build_cache_bytes);
    return {
      name,
      total_bytes: optNonNeg(row.total_bytes) ?? repo_bytes + git_bytes + build_cache_bytes,
      repo_bytes,
      git_bytes,
      build_cache_bytes,
      files: readNonNeg(row.files),
      truncated: row.truncated === true,
    };
  })
    .sort((a, b) => b.total_bytes - a.total_bytes || a.name.localeCompare(b.name))
    .slice(0, WORKSPACE_BREAKDOWN_MAX_ENTRIES);
  const sum = (f: (e: (typeof workspaces)[number]) => number) =>
    workspaces.reduce((s, e) => s + f(e), 0);
  const repo_bytes = optNonNeg(r.repo_bytes) ?? sum((e) => e.repo_bytes);
  const git_bytes = optNonNeg(r.git_bytes) ?? sum((e) => e.git_bytes);
  const build_cache_bytes = optNonNeg(r.build_cache_bytes) ?? sum((e) => e.build_cache_bytes);
  const parts = repo_bytes + git_bytes + build_cache_bytes;
  return {
    workspace_count: optNonNeg(r.workspace_count) ?? workspaces.length,
    total_bytes:
      optNonNeg(r.total_bytes) ?? (hasWs ? Math.max(sum((e) => e.total_bytes), parts) : parts),
    repo_bytes,
    git_bytes,
    build_cache_bytes,
    files: optNonNeg(r.files) ?? sum((e) => e.files),
    truncated: r.truncated === true,
    workspaces,
  };
}

const readGrowthParts = wOptObj({
  archive: "n?",
  projects: "n?",
  database: "n?",
  session_backups: "n?",
});

export function normalizeStorage(value: unknown) {
  const r = obj(value);
  if (!r) return null;
  const projects = place(r.projects);
  const db = obj(r.database);
  const fromRaw = obj(r.growth_from_parts);
  const sbc = obj(r.shared_build_cache);
  return {
    free_bytes: optNum(r.free_bytes),
    read_at_ms: optNum(r.read_at_ms),
    archive: place(r.archive),
    projects: projects && { ...projects, before: optNum(obj(r.projects)?.before) },
    workspaces: place(r.workspaces),
    workspace_breakdown: normalizeWorkspaceBreakdown(r.workspace_breakdown),
    shared_build_cache:
      sbc &&
      (typeof sbc.path === "string" ||
        optNonNeg(sbc.bytes) !== null ||
        typeof sbc.enabled === "boolean")
        ? {
            path: typeof sbc.path === "string" ? sbc.path.trim() : "",
            bytes: readNonNeg(sbc.bytes),
            files: readNonNeg(sbc.files),
            enabled: sbc.enabled === true,
          }
        : null,
    database: db && {
      bytes: optNum(db.bytes),
      log_bytes: optNum(db.log_bytes),
      tables: readMapped(db.tables, (e) => {
        const t = obj(e);
        const bytes = t ? optNum(t.bytes) : null;
        return t && typeof t.name === "string" && bytes !== null ? { name: t.name, bytes } : null;
      }),
    },
    test_databases: readMapped(r.test_databases, (e) => {
      const t = obj(e);
      return t && typeof t.role === "string"
        ? {
            role: t.role,
            name: typeof t.name === "string" ? t.name : null,
            bytes: optNum(t.bytes),
            schemas: optNum(t.schemas),
          }
        : null;
    }),
    growth_bytes_per_day: optNum(r.growth_bytes_per_day),
    growth_parts: readGrowthParts(r.growth_parts),
    growth_from_parts: fromRaw
      ? Object.fromEntries(Object.entries(fromRaw).map(([k, v]) => [k, optNum(v)]))
      : null,
    growth_excluded: Array.isArray(r.growth_excluded)
      ? r.growth_excluded.filter((p): p is string => typeof p === "string")
      : null,
    persistent_growth_bytes_per_day: optNum(r.persistent_growth_bytes_per_day),
    days_left: optNum(r.days_left),
    growth_from_ms: optNum(r.growth_from_ms),
    persistent_from_ms: optNum(r.persistent_from_ms),
  };
}

export function storageSize(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes)) return "—";
  const mb = bytes / MB;
  return mb < 1024 ? `${mb.toFixed(1)} MB` : `${(mb / 1024).toFixed(1)} GB`;
}

export type StorageHealth = NonNullable<ReturnType<typeof normalizeStorage>>;
export type BackupsHealth = ReturnType<typeof normalizeBackups>;

/** Shared pure projection of `/api/fleet` storage + backups for Hardware and Home. */
export function storageBreakdown(storage: StorageHealth, backups?: BackupsHealth | null) {
  const pgBytes = storage.database?.bytes ?? null;
  const bd = storage.workspace_breakdown;
  const wsBytes = bd?.total_bytes ?? storage.workspaces?.bytes ?? null;
  const dumpAtMs = backups?.dump?.at_ms ?? null;
  const bundleAtMs = backups?.bundle?.at_ms ?? null;
  const backupsAt = [dumpAtMs, bundleAtMs].filter((v): v is number => v !== null);
  return {
    daysLeft: storage.days_left, freeBytes: storage.free_bytes,
    growthBytesPerDay: storage.persistent_growth_bytes_per_day, pgBytes, dumpAtMs, bundleAtMs,
    lastBackupAtMs: backupsAt.length > 0 ? Math.max(...backupsAt) : null,
    topTables: [...(storage.database?.tables ?? [])]
      .sort((a, b) => b.bytes - a.bytes || a.name.localeCompare(b.name)).slice(0, 5)
      .map((t) => ({ name: t.name, bytes: t.bytes, sharePct: pgBytes && pgBytes > 0 ? Math.min(100, (t.bytes / pgBytes) * 100) : null })),
    workspaces: wsBytes === null ? null : {
      totalBytes: wsBytes, count: bd?.workspace_count ?? null,
      repoBytes: bd?.repo_bytes ?? null, gitBytes: bd?.git_bytes ?? null, buildCacheBytes: bd?.build_cache_bytes ?? null,
      top: (bd?.workspaces ?? []).slice(0, 5).map((w) => ({ name: w.name, bytes: w.total_bytes })),
    },
  };
}

const normalizeBackupRecord = (value: unknown) => {
  const r = obj(value);
  const at = r ? optNum(r.at_ms) : null;
  return !r || at === null
    ? null
    : { at_ms: at, key: typeof r.key === "string" ? r.key : null, bytes: optNum(r.bytes) };
};

export const normalizeBackups = wOptObj({
  dump: normalizeBackupRecord,
  bundle: normalizeBackupRecord,
});

export function normalizeWorkspaceBackend(value: unknown): string | null {
  const direct = trimStr(value);
  if (direct !== null) return direct;
  const r = obj(value);
  if (!r) return null;
  for (const k of ["active", "name", "backend", "root", "configured"] as const) {
    const c = trimStr(r[k]);
    if (c !== null) return c;
  }
  return null;
}
