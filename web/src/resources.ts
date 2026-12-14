import { decodeFiniteNumber, decodeOrNull, decodeRecord } from "./framework/decoders.ts";
import { missionName } from "./ordering.ts";

export const MEMORY_WARN_BYTES = 4 * 1024 ** 3;
const MB = 1024 ** 2;
const WORKSPACE_BREAKDOWN_MAX_ENTRIES = 32;

export interface Memory {
  available_bytes: number | null;
  total_bytes: number | null;
  warn_bytes: number;
}
export interface GateRoom {
  mission: number;
  name: string;
  task: number | null;
  since_ms: number | null;
  last_ms: number | null;
  waits: number;
  escalated: boolean;
}
interface StoragePlace {
  path: string;
  bytes: number;
  files: number | null;
}
interface WorkspaceDiskUsage {
  name: string;
  total_bytes: number;
  repo_bytes: number;
  git_bytes: number;
  build_cache_bytes: number;
  files: number;
  truncated: boolean;
}
interface WorkspaceBreakdown {
  workspace_count: number;
  total_bytes: number;
  repo_bytes: number;
  git_bytes: number;
  build_cache_bytes: number;
  files: number;
  truncated: boolean;
  workspaces: WorkspaceDiskUsage[];
}
interface SharedBuildCache {
  path: string;
  bytes: number;
  files: number;
  enabled: boolean;
}
interface TestDatabase {
  role: string;
  name: string | null;
  bytes: number | null;
  schemas: number | null;
}
interface BackupRecord {
  at_ms: number;
  key: string | null;
  bytes: number | null;
}
export interface Backups {
  dump: BackupRecord | null;
  bundle: BackupRecord | null;
}

export interface Storage {
  free_bytes: number | null;
  read_at_ms: number | null;
  archive: StoragePlace | null;
  projects: (StoragePlace & { before: number | null }) | null;
  workspaces: StoragePlace | null;
  workspace_breakdown: WorkspaceBreakdown | null;
  shared_build_cache: SharedBuildCache | null;
  database: {
    bytes: number | null;
    log_bytes: number | null;
    tables: Array<{ name: string; bytes: number }>;
  } | null;
  test_databases: TestDatabase[];
  growth_bytes_per_day: number | null;
  growth_parts: {
    archive: number | null;
    projects: number | null;
    database: number | null;
    session_backups: number | null;
  } | null;
  growth_from_parts: Record<string, number | null> | null;
  growth_excluded: string[] | null;
  persistent_growth_bytes_per_day: number | null;
  days_left: number | null;
  growth_from_ms: number | null;
  persistent_from_ms: number | null;
}

const decodeObjectOrNull = decodeOrNull(decodeRecord);
const optNum = decodeOrNull(decodeFiniteNumber);
const obj = (v: unknown): Record<string, unknown> | null =>
  decodeObjectOrNull(v) as Record<string, unknown> | null;
const nonNeg = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v) && v >= 0 ? v : null;
const trimStr = (v: unknown): string | null =>
  typeof v === "string" && v.trim() !== "" ? v.trim() : null;

export function normalizeMemory(value: unknown): Memory | null {
  const r = obj(value);
  if (!r) return null;
  const warn = optNum(r.warn_bytes);
  return {
    available_bytes: optNum(r.available_bytes),
    total_bytes: optNum(r.total_bytes),
    warn_bytes: warn !== null && warn > 0 ? warn : MEMORY_WARN_BYTES,
  };
}

export function normalizeGateRoom(value: unknown): GateRoom[] | null {
  if (!Array.isArray(value)) return null;
  return value.flatMap((entry) => {
    const r = obj(entry),
      mission = r ? optNum(r.mission) : null;
    if (!r || mission === null) return [];
    return [
      {
        mission,
        name: missionName({ id: mission, text: typeof r.text === "string" ? r.text : null }),
        task: optNum(r.task),
        since_ms: optNum(r.since_ms),
        last_ms: optNum(r.last_ms),
        waits: optNum(r.waits) ?? 0,
        escalated: r.escalated === true,
      },
    ];
  });
}

function place(value: unknown): StoragePlace | null {
  const r = obj(value),
    bytes = r ? optNum(r.bytes) : null;
  return !r || bytes === null
    ? null
    : { path: typeof r.path === "string" ? r.path : "", bytes, files: optNum(r.files) };
}

function normalizeWorkspaceBreakdown(value: unknown): WorkspaceBreakdown | null {
  const r = obj(value);
  if (!r) return null;
  const hasWs = Array.isArray(r.workspaces);
  if (nonNeg(r.workspace_count) === null && nonNeg(r.total_bytes) === null && !hasWs) return null;
  const workspaces = (hasWs ? (r.workspaces as unknown[]) : [])
    .flatMap((entry): WorkspaceDiskUsage[] => {
      const row = obj(entry),
        name = typeof row?.name === "string" ? row.name.trim() : "";
      if (!row || !name) return [];
      const repo_bytes = nonNeg(row.repo_bytes) ?? 0,
        git_bytes = nonNeg(row.git_bytes) ?? 0,
        build_cache_bytes = nonNeg(row.build_cache_bytes) ?? 0;
      return [
        {
          name,
          total_bytes: nonNeg(row.total_bytes) ?? repo_bytes + git_bytes + build_cache_bytes,
          repo_bytes,
          git_bytes,
          build_cache_bytes,
          files: nonNeg(row.files) ?? 0,
          truncated: row.truncated === true,
        },
      ];
    })
    .sort((a, b) => b.total_bytes - a.total_bytes || a.name.localeCompare(b.name))
    .slice(0, WORKSPACE_BREAKDOWN_MAX_ENTRIES);
  const sum = (f: (e: WorkspaceDiskUsage) => number) => workspaces.reduce((s, e) => s + f(e), 0);
  const repo_bytes = nonNeg(r.repo_bytes) ?? sum((e) => e.repo_bytes);
  const git_bytes = nonNeg(r.git_bytes) ?? sum((e) => e.git_bytes);
  const build_cache_bytes = nonNeg(r.build_cache_bytes) ?? sum((e) => e.build_cache_bytes);
  const parts = repo_bytes + git_bytes + build_cache_bytes;
  return {
    workspace_count: nonNeg(r.workspace_count) ?? workspaces.length,
    total_bytes:
      nonNeg(r.total_bytes) ??
      (hasWs
        ? Math.max(
            sum((e) => e.total_bytes),
            parts,
          )
        : parts),
    repo_bytes,
    git_bytes,
    build_cache_bytes,
    files: nonNeg(r.files) ?? sum((e) => e.files),
    truncated: r.truncated === true,
    workspaces,
  };
}

export function normalizeStorage(value: unknown): Storage | null {
  const r = obj(value);
  if (!r) return null;
  const projects = place(r.projects),
    db = obj(r.database),
    parts = obj(r.growth_parts),
    fromRaw = obj(r.growth_from_parts),
    sbc = obj(r.shared_build_cache);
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
        nonNeg(sbc.bytes) !== null ||
        typeof sbc.enabled === "boolean")
        ? {
            path: typeof sbc.path === "string" ? sbc.path.trim() : "",
            bytes: nonNeg(sbc.bytes) ?? 0,
            files: nonNeg(sbc.files) ?? 0,
            enabled: sbc.enabled === true,
          }
        : null,
    database: db && {
      bytes: optNum(db.bytes),
      log_bytes: optNum(db.log_bytes),
      tables: (Array.isArray(db.tables) ? db.tables : []).flatMap((e) => {
        const t = obj(e),
          bytes = t ? optNum(t.bytes) : null;
        return t && typeof t.name === "string" && bytes !== null ? [{ name: t.name, bytes }] : [];
      }),
    },
    test_databases: (Array.isArray(r.test_databases) ? r.test_databases : []).flatMap((e) => {
      const t = obj(e);
      return t && typeof t.role === "string"
        ? [
            {
              role: t.role,
              name: typeof t.name === "string" ? t.name : null,
              bytes: optNum(t.bytes),
              schemas: optNum(t.schemas),
            },
          ]
        : [];
    }),
    growth_bytes_per_day: optNum(r.growth_bytes_per_day),
    growth_parts: parts && {
      archive: optNum(parts.archive),
      projects: optNum(parts.projects),
      database: optNum(parts.database),
      session_backups: optNum(parts.session_backups),
    },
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

function normalizeBackupRecord(value: unknown): BackupRecord | null {
  const r = obj(value),
    at = r ? optNum(r.at_ms) : null;
  return !r || at === null
    ? null
    : { at_ms: at, key: typeof r.key === "string" ? r.key : null, bytes: optNum(r.bytes) };
}

export function normalizeBackups(value: unknown): Backups | null {
  const r = obj(value);
  return r
    ? { dump: normalizeBackupRecord(r.dump), bundle: normalizeBackupRecord(r.bundle) }
    : null;
}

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
