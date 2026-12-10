// Shared types, pure normalizers, and formatting helpers for `#/hardware`
// (`GET /api/hardware?window=1h|6h|24h|7d&node=<all|name>`).
//
// Pure (zero DOM / React imports) so both Vite UI components and `node --test`
// can execute this module directly. The rollout ADT/parser lives in the
// equally-pure `nodes.ts` (Issue #350).

import { pressureOf, type HostPressure } from "./hostPressureMute.ts";
import { rolloutOf, type NodeRollout } from "./nodes.ts";
import { readObjectOrNull as obj, readOptionalNumber as num } from "./wire.ts";

export const HARDWARE_WINDOWS = ["1h", "6h", "24h", "7d"] as const;
export type HardwareWindow = (typeof HARDWARE_WINDOWS)[number];

export type HardwareNodeKind = "node-v1" | "node-p1" | "control-plane" | "relay";

export type HardwareTrafficCapKind = "hard" | "free";

/** A host's network traffic this calendar month, from a periodic snapshot. */
export interface HardwareNodeTraffic {
  month: string;
  tx_bytes: number;
  rx_bytes: number | null;
  cap_bytes: number | null;
  cap_kind: HardwareTrafficCapKind | null;
  est_usd: number | null;
  tier: string | null;
  tripped: boolean;
}

export type HardwareDiskRole = "root" | "data" | "memory" | "other";

export interface HardwareDisk {
  mount_point: string;
  fs_type: string;
  role: HardwareDiskRole;
  read_only: boolean;
  total_bytes: number;
  avail_bytes: number;
  used_pct: number;
}

export interface HardwareNodePower {
  on_ac: boolean;
  battery_pct: number | null;
  charging: boolean;
  remaining_mins: number | null;
}

export interface HardwareNode {
  name: string;
  kind: HardwareNodeKind;
  state: string;
  schedulable: boolean | null;
  /** Issue #622: false for a machine that sleeps (its loss is no outage);
   * true for a server, and for an answer from before the field. */
  always_on: boolean;
  arch: string | null;
  os: string | null;
  labels: string[];
  cores: number | null;
  load1: number | null;
  cpu_pct: number | null;
  mem_total_bytes: number | null;
  mem_available_bytes: number | null;
  mem_used_bytes: number | null;
  mem_used_pct: number | null;
  disk_total_bytes: number | null;
  disk_free_bytes: number | null;
  disks: HardwareDisk[];
  tmpfs_free_mb: number | null;
  tmpfs_total_mb: number | null;
  ephemeral_ram_budget_bytes: number | null;
  gpu: string | null;
  power: HardwareNodePower | null;
  build_sha: string | null;
  node_version: string | null;
  /** Issue #350 rollout verdict for node-v1 cards; null for p1/control-plane
   * cards and when no release is active or the projection is malformed. */
  rollout: NodeRollout | null;
  /** Issue #621: the severe pressure kinds of a live node, each with its
   * episode's start; empty when none (or from an older server). */
  pressure: HostPressure[];
  /** Monthly traffic; null when no snapshot reports it. */
  traffic: HardwareNodeTraffic | null;
  last_seen_ms: number | null;
  samples_count: number;
}

export interface HardwareSeriesPoint {
  at_ms: number;
  cpu_pct: number | null;
  load1: number | null;
  mem_used_pct: number | null;
  mem_used_bytes: number | null;
  mem_total_bytes: number | null;
  tokens: number;
  input_tokens: number;
  output_tokens: number;
  cache_tokens: number;
  usd: number;
  samples: number;
}

export interface HardwareSummary {
  current_cpu_pct: number | null;
  avg_cpu_pct: number | null;
  peak_cpu_pct: number | null;
  current_mem_used_pct: number | null;
  avg_mem_used_pct: number | null;
  peak_mem_used_pct: number | null;
  total_tokens: number;
  input_tokens: number;
  output_tokens: number;
  cache_tokens: number;
  total_usd: number;
  live_nodes: number;
  total_nodes: number;
  total_cores: number;
  total_mem_bytes: number;
  used_mem_bytes: number;
  total_disk_bytes: number;
  free_disk_bytes: number;
}

export interface HardwareResponse {
  generated_at_ms: number | null;
  window: HardwareWindow;
  since_ms: number;
  until_ms: number;
  step_ms: number;
  selected_node: string | null;
  tokens_scope: "fleet" | "node";
  summary: HardwareSummary;
  nodes: HardwareNode[];
  series: HardwareSeriesPoint[];
}

const nonNegNum = (v: unknown): number => {
  const n = num(v);
  return n !== null && n >= 0 ? n : 0;
};

const txt = (v: unknown): string | null =>
  typeof v === "string" && v.trim() !== "" ? v.trim() : null;

function gpuText(raw: unknown): string | null {
  if (typeof raw === "string") return txt(raw);
  if (!Array.isArray(raw) || raw.length === 0) return null;
  const first = obj(raw[0]);
  const name = txt(first?.name)?.replace(/^NVIDIA\s+(GeForce\s+)?/, "");
  if (!name) return null;
  const mb = num(first?.memory_mb);
  return mb === null ? name : `${name} ${Math.round(mb / 1024)}G`;
}

function powerOf(raw: unknown): HardwareNodePower | null {
  const power = obj(raw);
  if (!power || typeof power.on_ac !== "boolean") return null;
  const pct = num(power.battery_pct);
  const mins = num(power.remaining_mins);
  return {
    on_ac: power.on_ac,
    battery_pct: pct === null ? null : Math.max(0, Math.min(100, Math.round(pct))),
    charging: power.charging === true,
    remaining_mins: mins === null || mins < 0 ? null : Math.round(mins),
  };
}

const DISK_ROLES = new Set<HardwareDiskRole>(["root", "data", "memory", "other"]);

function trafficOf(raw: unknown): HardwareNodeTraffic | null {
  const t = obj(raw);
  const month = txt(t?.month);
  const tx = num(t?.tx_bytes);
  if (!t || !month || tx === null || tx < 0) return null;
  const nonNeg = (v: unknown): number | null => {
    const n = num(v);
    return n !== null && n >= 0 ? n : null;
  };
  const cap = nonNeg(t.cap_bytes);
  return {
    month,
    tx_bytes: tx,
    rx_bytes: nonNeg(t.rx_bytes),
    cap_bytes: cap !== null && cap > 0 ? cap : null,
    cap_kind: t.cap_kind === "hard" || t.cap_kind === "free" ? t.cap_kind : null,
    est_usd: nonNeg(t.est_usd),
    tier: txt(t.tier),
    tripped: t.tripped === true,
  };
}

/** Share of the monthly cap sent so far, or null without a cap. */
export function trafficUsedPct(t: HardwareNodeTraffic): number | null {
  if (t.cap_bytes === null || t.cap_bytes <= 0) return null;
  return (t.tx_bytes / t.cap_bytes) * 100;
}

/** Tone of a traffic meter: a hard cap warns early; a free tier only past it. */
export function trafficTone(t: HardwareNodeTraffic): "ok" | "warn" | "bad" {
  if (t.tripped) return "bad";
  const pct = trafficUsedPct(t);
  if (pct === null) return "ok";
  if (t.cap_kind === "hard") return pct >= 95 ? "bad" : pct >= 80 ? "warn" : "ok";
  if (t.cap_kind === "free" && pct >= 100) return "warn";
  return "ok";
}

function parseDisks(raw: unknown): HardwareDisk[] {
  if (!Array.isArray(raw)) return [];
  const out: HardwareDisk[] = [];
  for (const item of raw) {
    const d = obj(item);
    if (!d) continue;
    const mountPoint = txt(d.mount_point);
    const fsType = txt(d.fs_type) ?? "unknown";
    const roleRaw = txt(d.role);
    const totalBytes = num(d.total_bytes);
    const availBytes = num(d.avail_bytes);
    const usedPct = num(d.used_pct);
    if (
      !mountPoint ||
      !roleRaw ||
      !DISK_ROLES.has(roleRaw as HardwareDiskRole) ||
      totalBytes === null ||
      totalBytes < 0 ||
      availBytes === null ||
      availBytes < 0 ||
      availBytes > totalBytes ||
      usedPct === null ||
      usedPct < 0 ||
      usedPct > 100
    ) {
      continue;
    }
    out.push({
      mount_point: mountPoint,
      fs_type: fsType,
      role: roleRaw as HardwareDiskRole,
      read_only: d.read_only === true,
      total_bytes: totalBytes,
      avail_bytes: availBytes,
      used_pct: Math.round(usedPct),
    });
  }
  return out;
}

const ROLE_ORDER: Record<HardwareDiskRole, number> = {
  root: 0,
  data: 1,
  other: 2,
  memory: 3,
};

/** Return physical (non-memory) disks ordered `root` -> `data` -> `other`, then mount path. */
export function physicalDisks(disks: readonly HardwareDisk[]): HardwareDisk[] {
  return disks
    .filter((d) => d.role !== "memory")
    .slice()
    .sort((a, b) => ROLE_ORDER[a.role] - ROLE_ORDER[b.role] || a.mount_point.localeCompare(b.mount_point));
}

/** Build the canonical `/api/hardware` request URL for window + optional node scope. */
export function hardwareUrl(
  window: HardwareWindow = "24h",
  node: string | null = null,
): string {
  const w = HARDWARE_WINDOWS.includes(window) ? window : "24h";
  const trimmedNode = node?.trim() ?? "";
  if (!trimmedNode || trimmedNode === "all") {
    return `/api/hardware?window=${encodeURIComponent(w)}`;
  }
  return `/api/hardware?window=${encodeURIComponent(w)}&node=${encodeURIComponent(trimmedNode)}`;
}

/** Strict normalizer for `GET /api/hardware`; throws on malformed top-level answers. */
export function normalizeHardware(raw: unknown): HardwareResponse {
  const root = obj(raw);
  if (!root || !Array.isArray(root.nodes) || !Array.isArray(root.series)) {
    throw new Error("not a valid hardware telemetry payload");
  }
  const rawWindow = txt(root.window);
  const window: HardwareWindow =
    rawWindow && (HARDWARE_WINDOWS as readonly string[]).includes(rawWindow)
      ? (rawWindow as HardwareWindow)
      : "24h";

  const nodes: HardwareNode[] = [];
  for (const item of root.nodes) {
    const n = obj(item);
    const name = txt(n?.name);
    if (!n || !name) {
      throw new Error("not a valid hardware telemetry payload: malformed node entry");
    }
    const rawKind = txt(n.kind);
    const kind: HardwareNodeKind =
      rawKind === "node-p1" || rawKind === "control-plane" || rawKind === "relay"
        ? rawKind
        : "node-v1";
    const labels = Array.isArray(n.labels)
      ? n.labels.filter((l): l is string => typeof l === "string" && l.trim() !== "")
      : [];
    nodes.push({
      name,
      kind,
      state: txt(n.state) ?? "live",
      schedulable: typeof n.schedulable === "boolean" ? n.schedulable : null,
      always_on: n.always_on !== false,
      arch: txt(n.arch),
      os: txt(n.os),
      labels,
      cores: num(n.cores),
      load1: num(n.load1),
      cpu_pct: num(n.cpu_pct),
      mem_total_bytes: num(n.mem_total_bytes),
      mem_available_bytes: num(n.mem_available_bytes),
      mem_used_bytes: num(n.mem_used_bytes),
      mem_used_pct: num(n.mem_used_pct),
      disk_total_bytes: num(n.disk_total_bytes),
      disk_free_bytes: num(n.disk_free_bytes),
      disks: parseDisks(n.disks),
      tmpfs_free_mb: num(n.tmpfs_free_mb),
      tmpfs_total_mb: num(n.tmpfs_total_mb),
      ephemeral_ram_budget_bytes: num(n.ephemeral_ram_budget_bytes),
      gpu: gpuText(n.gpu),
      power: powerOf(n.power),
      build_sha: txt(n.build_sha),
      node_version: txt(n.node_version),
      rollout: rolloutOf(n.rollout),
      pressure: pressureOf(n.pressure),
      traffic: trafficOf(n.traffic),
      last_seen_ms: num(n.last_seen_ms),
      samples_count: Math.max(0, Math.round(nonNegNum(n.samples_count))),
    });
  }

  const series: HardwareSeriesPoint[] = [];
  for (const item of root.series) {
    const pt = obj(item);
    const atMs = num(pt?.at_ms);
    if (!pt || atMs === null) {
      throw new Error("not a valid hardware telemetry payload: malformed series entry");
    }
    series.push({
      at_ms: atMs,
      cpu_pct: num(pt.cpu_pct),
      load1: num(pt.load1),
      mem_used_pct: num(pt.mem_used_pct),
      mem_used_bytes: num(pt.mem_used_bytes),
      mem_total_bytes: num(pt.mem_total_bytes),
      tokens: nonNegNum(pt.tokens),
      input_tokens: nonNegNum(pt.input_tokens),
      output_tokens: nonNegNum(pt.output_tokens),
      cache_tokens: nonNegNum(pt.cache_tokens),
      usd: nonNegNum(pt.usd),
      samples: Math.max(0, Math.round(nonNegNum(pt.samples))),
    });
  }

  if (root.summary !== undefined && !obj(root.summary)) {
    throw new Error("not a valid hardware telemetry payload: malformed summary");
  }
  const sum = obj(root.summary) ?? {};
  return {
    generated_at_ms: num(root.generated_at_ms),
    window,
    since_ms: num(root.since_ms) ?? series[0]?.at_ms ?? 0,
    until_ms: num(root.until_ms) ?? series[series.length - 1]?.at_ms ?? 0,
    step_ms: num(root.step_ms) ?? 60_000,
    selected_node: txt(root.selected_node),
    tokens_scope: root.tokens_scope === "node" ? "node" : "fleet",
    summary: {
      current_cpu_pct: num(sum.current_cpu_pct),
      avg_cpu_pct: num(sum.avg_cpu_pct),
      peak_cpu_pct: num(sum.peak_cpu_pct),
      current_mem_used_pct: num(sum.current_mem_used_pct),
      avg_mem_used_pct: num(sum.avg_mem_used_pct),
      peak_mem_used_pct: num(sum.peak_mem_used_pct),
      total_tokens: nonNegNum(sum.total_tokens),
      input_tokens: nonNegNum(sum.input_tokens),
      output_tokens: nonNegNum(sum.output_tokens),
      cache_tokens: nonNegNum(sum.cache_tokens),
      total_usd: nonNegNum(sum.total_usd),
      live_nodes: Math.max(0, Math.round(nonNegNum(sum.live_nodes))),
      total_nodes: Math.max(0, Math.round(nonNegNum(sum.total_nodes))),
      total_cores: Math.max(0, Math.round(nonNegNum(sum.total_cores))),
      total_mem_bytes: nonNegNum(sum.total_mem_bytes),
      used_mem_bytes: nonNegNum(sum.used_mem_bytes),
      total_disk_bytes: nonNegNum(sum.total_disk_bytes),
      free_disk_bytes: nonNegNum(sum.free_disk_bytes),
    },
    nodes,
    series,
  };
}

/** Compact human token counter (`0`, `842`, `12.4K`, `3.5M`, `1.2B`). */
export function formatCompactTokens(tokens: number | null | undefined): string {
  if (tokens === null || tokens === undefined || !Number.isFinite(tokens) || tokens < 0) return "—";
  if (tokens === 0) return "0";
  if (tokens < 1_000) return String(Math.round(tokens));
  if (tokens < 1_000_000) {
    const k = tokens / 1_000;
    return k < 10 ? `${k.toFixed(1)}K` : `${Math.round(k)}K`;
  }
  if (tokens < 1_000_000_000) {
    const m = tokens / 1_000_000;
    return m < 10 ? `${m.toFixed(1)}M` : `${Math.round(m)}M`;
  }
  return `${(tokens / 1_000_000_000).toFixed(1)}B`;
}

/** Compact percentage string with 1 decimal (`18.4%`), `"—"` when null. */
export function formatPct(pct: number | null | undefined): string {
  if (pct === null || pct === undefined || !Number.isFinite(pct)) return "—";
  return `${pct.toFixed(1)}%`;
}

/** Bytes formatted concisely (`"512M"`, `"7.5G"`, `"2.0T"`, `"—"` when null). */
export function formatMemBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined || !Number.isFinite(bytes) || bytes < 0) return "—";
  const gib = bytes / 1024 ** 3;
  if (gib < 1) {
    return `${Math.round(bytes / 1024 ** 2)}M`;
  }
  if (gib >= 1024) {
    return `${(gib / 1024).toFixed(1)}T`;
  }
  return gib < 10 ? `${gib.toFixed(1)}G` : `${Math.round(gib)}G`;
}

/** Format timestamp bucket label concisely for the given window span. */
export function formatBucketLabel(atMs: number, window: HardwareWindow): string {
  if (!Number.isFinite(atMs)) return "";
  const d = new Date(atMs);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  if (window === "7d") {
    const mo = d.getMonth() + 1;
    const day = d.getDate();
    return `${mo}/${day} ${hh}:00`;
  }
  return `${hh}:${mm}`;
}

/** How much of a series the 1-minute sampler has filled: `empty` (no bucket
 * holds a CPU/memory sample), `warming` (1–2 such buckets, the ring just
 * started), `ready` otherwise. Tokens come from the ledger, not the ring. */
export type TelemetryPhase = "empty" | "warming" | "ready";

export interface TelemetryCoverage {
  phase: TelemetryPhase;
  /** Buckets holding a CPU or memory reading. */
  sampledBuckets: number;
  /** Node samples summed over every bucket. */
  totalSamples: number;
  hasCpu: boolean;
  hasMem: boolean;
  hasTokens: boolean;
  maxTokens: number;
}

/** What the chart can draw from a series: which measures exist and its phase. */
export function telemetryCoverage(series: readonly HardwareSeriesPoint[]): TelemetryCoverage {
  let sampledBuckets = 0;
  let totalSamples = 0;
  let hasCpu = false;
  let hasMem = false;
  let maxTokens = 0;
  for (const pt of series) {
    const cpu = pt.cpu_pct !== null;
    const mem = pt.mem_used_pct !== null;
    if (cpu || mem) sampledBuckets += 1;
    hasCpu ||= cpu;
    hasMem ||= mem;
    totalSamples += pt.samples;
    if (pt.tokens > maxTokens) maxTokens = pt.tokens;
  }
  const phase: TelemetryPhase = sampledBuckets === 0 ? "empty" : sampledBuckets <= 2 ? "warming" : "ready";
  return { phase, sampledBuckets, totalSamples, hasCpu, hasMem, hasTokens: maxTokens > 0, maxTokens };
}

/** Indices whose value is present while both neighbours are absent: a line
 * cannot draw a lone point, so the chart marks each with a dot. */
export function isolatedIndices(
  series: readonly HardwareSeriesPoint[],
  pick: (pt: HardwareSeriesPoint) => number | null,
): number[] {
  const out: number[] = [];
  for (let i = 0; i < series.length; i += 1) {
    if (pick(series[i]!) === null) continue;
    const prev = i > 0 ? pick(series[i - 1]!) : null;
    const next = i < series.length - 1 ? pick(series[i + 1]!) : null;
    if (prev === null && next === null) out.push(i);
  }
  return out;
}

/** The bucket nearest `atMs` (series sorted by `at_ms`); -1 for an empty series. */
export function nearestBucket(series: readonly HardwareSeriesPoint[], atMs: number): number {
  if (series.length === 0 || !Number.isFinite(atMs)) return -1;
  let lo = 0;
  let hi = series.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (series[mid]!.at_ms < atMs) lo = mid + 1;
    else hi = mid;
  }
  if (lo > 0 && atMs - series[lo - 1]!.at_ms < series[lo]!.at_ms - atMs) return lo - 1;
  return lo;
}

/** A node's disk as it can be said: free of total, the total alone (v1
 * nodes report capacity, not free space), or nothing known. */
export type DiskSpace =
  | { kind: "free"; free_bytes: number; total_bytes: number | null }
  | { kind: "total"; total_bytes: number }
  | null;

export function diskSpace(freeBytes: number | null, totalBytes: number | null): DiskSpace {
  if (freeBytes !== null) return { kind: "free", free_bytes: freeBytes, total_bytes: totalBytes };
  if (totalBytes !== null) return { kind: "total", total_bytes: totalBytes };
  return null;
}

/** `used / total` in compact bytes (`604G / 1.9T`); the total alone when no
 * used figure is known; `"—"` when neither is. */
export function usedOfTotalText(usedBytes: number | null, totalBytes: number | null): string {
  if (totalBytes === null) return usedBytes === null ? "—" : formatMemBytes(usedBytes);
  if (usedBytes === null) return formatMemBytes(totalBytes);
  return `${formatMemBytes(usedBytes)} / ${formatMemBytes(totalBytes)}`;
}

export interface PctAxisScale {
  max: number;
  ticks: readonly number[];
  over100: boolean;
}

/** Y-axis scale: `[0, 100]` until a visible CPU/mem sample exceeds 100%, then `ceil(max/50)*50`. */
export function pctAxisScale(
  series: readonly HardwareSeriesPoint[],
  visible: { cpu: boolean; mem: boolean } = { cpu: true, mem: true },
): PctAxisScale {
  let maxPct = 0;
  for (const pt of series) {
    if (visible.cpu && pt.cpu_pct !== null && Number.isFinite(pt.cpu_pct) && pt.cpu_pct > maxPct) maxPct = pt.cpu_pct;
    if (visible.mem && pt.mem_used_pct !== null && Number.isFinite(pt.mem_used_pct) && pt.mem_used_pct > maxPct) maxPct = pt.mem_used_pct;
  }
  if (maxPct <= 100) return { max: 100, ticks: [0, 25, 50, 75, 100], over100: false };
  const max = Math.ceil(maxPct / 50) * 50;
  const intervals = max % 150 === 0 && max <= 300 ? 3 : max % 4 === 0 ? 4 : max % 3 === 0 ? 3 : 5;
  return { max, ticks: Array.from({ length: intervals + 1 }, (_, i) => (i * max) / intervals), over100: true };
}
