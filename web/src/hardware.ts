import { peekApi, readApi } from "./api.ts";
import { pressureOf } from "./hostPressureMute.ts";
import { gpuText, powerOf, rolloutOf } from "./nodes.ts";
import {
  readEnum,
  readNonNeg,
  readObjectOrNull as obj,
  readOptNonNeg as optNonNeg,
  readOptionalNumber as num,
  readTrimmedText as txt,
  wBool,
  wEnum,
  wObj,
} from "./wire.ts";

export const HARDWARE_WINDOWS = ["1h", "6h", "24h", "7d"] as const;
export type HardwareWindow = (typeof HARDWARE_WINDOWS)[number];
const NODE_KINDS = ["node-v1", "node-p1", "control-plane", "relay"] as const;
export type HardwareTrafficCapKind = "hard" | "free";
const DISK_ROLES = ["root", "data", "memory", "other"] as const;
export type HardwareDiskRole = (typeof DISK_ROLES)[number];

const roundNonNeg = (v: unknown): number => Math.max(0, Math.round(readNonNeg(v)));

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

export interface HardwareDisk {
  mount_point: string;
  fs_type: string;
  role: HardwareDiskRole;
  read_only: boolean;
  total_bytes: number;
  avail_bytes: number;
  used_pct: number;
}

function trafficOf(raw: unknown): HardwareNodeTraffic | null {
  const t = obj(raw);
  const month = txt(t?.month);
  const tx = num(t?.tx_bytes);
  if (!t || !month || tx === null || tx < 0) return null;
  const cap = optNonNeg(t.cap_bytes);
  return {
    month,
    tx_bytes: tx,
    rx_bytes: optNonNeg(t.rx_bytes),
    cap_bytes: cap !== null && cap > 0 ? cap : null,
    cap_kind: t.cap_kind === "hard" || t.cap_kind === "free" ? t.cap_kind : null,
    est_usd: optNonNeg(t.est_usd),
    tier: txt(t.tier),
    tripped: t.tripped === true,
  };
}

export const trafficUsedPct = (t: HardwareNodeTraffic): number | null =>
  t.cap_bytes !== null && t.cap_bytes > 0 ? (t.tx_bytes / t.cap_bytes) * 100 : null;

export function trafficTone(t: HardwareNodeTraffic): "ok" | "warn" | "bad" {
  if (t.tripped) return "bad";
  const pct = trafficUsedPct(t);
  if (pct === null) return "ok";
  if (t.cap_kind === "hard") return pct >= 95 ? "bad" : pct >= 80 ? "warn" : "ok";
  return t.cap_kind === "free" && pct >= 100 ? "warn" : "ok";
}

function parseDisks(raw: unknown): HardwareDisk[] {
  if (!Array.isArray(raw)) return [];
  const out: HardwareDisk[] = [];
  for (const item of raw) {
    const d = obj(item);
    const mountPoint = txt(d?.mount_point);
    const roleRaw = txt(d?.role);
    const totalBytes = num(d?.total_bytes);
    const availBytes = num(d?.avail_bytes);
    const usedPct = num(d?.used_pct);
    if (
      !d ||
      !mountPoint ||
      !roleRaw ||
      !(DISK_ROLES as readonly string[]).includes(roleRaw) ||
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
      fs_type: txt(d.fs_type) ?? "unknown",
      role: roleRaw as HardwareDiskRole,
      read_only: d.read_only === true,
      total_bytes: totalBytes,
      avail_bytes: availBytes,
      used_pct: Math.round(usedPct),
    });
  }
  return out;
}

const ROLE_ORDER: Record<HardwareDiskRole, number> = { root: 0, data: 1, other: 2, memory: 3 };
export const physicalDisks = (disks: readonly HardwareDisk[]): HardwareDisk[] =>
  disks
    .filter((d) => d.role !== "memory")
    .sort((a, b) => ROLE_ORDER[a.role] - ROLE_ORDER[b.role] || a.mount_point.localeCompare(b.mount_point));

export function hardwareUrl(window: HardwareWindow = "24h", node: string | null = null): string {
  const w = HARDWARE_WINDOWS.includes(window) ? window : "24h";
  const trimmed = node?.trim() ?? "";
  return !trimmed || trimmed === "all"
    ? `/api/hardware?window=${encodeURIComponent(w)}`
    : `/api/hardware?window=${encodeURIComponent(w)}&node=${encodeURIComponent(trimmed)}`;
}

const hardwareNodeScope = (node: string | null): string | null => {
  const trimmed = node?.trim() ?? "";
  return !trimmed || trimmed === "all" ? null : trimmed;
};

export function hardwareScopeMatches(
  data: Pick<HardwareResponse, "window" | "selected_node">,
  window: HardwareWindow,
  selectedNode: string | null,
): boolean {
  const w = HARDWARE_WINDOWS.includes(window) ? window : "24h";
  return data.window === w && (data.selected_node ?? null) === hardwareNodeScope(selectedNode);
}

const readHardwareNodeFields = wObj({
  kind: wEnum(NODE_KINDS, "node-v1"),
  state: (v) => txt(v) ?? "live",
  schedulable: "b?",
  always_on: wBool(true),
  arch: "s~?",
  os: "s~?",
  labels: "s[]",
  cores: "n?",
  load1: "n?",
  cpu_pct: "n?",
  mem_total_bytes: "n?",
  mem_available_bytes: "n?",
  mem_used_bytes: "n?",
  mem_used_pct: "n?",
  disk_total_bytes: "n?",
  disk_free_bytes: "n?",
  disks: parseDisks,
  tmpfs_free_mb: "n?",
  tmpfs_total_mb: "n?",
  ephemeral_ram_budget_bytes: "n?",
  gpu: gpuText,
  power: powerOf,
  build_sha: "s~?",
  node_version: "s~?",
  rollout: rolloutOf,
  pressure: pressureOf,
  traffic: trafficOf,
  last_seen_ms: "n?",
  samples_count: roundNonNeg,
});
export type HardwareNode = ReturnType<typeof readHardwareNodeFields> & { name: string };

const readSeriesPointFields = wObj({
  cpu_pct: "n?",
  load1: "n?",
  mem_used_pct: "n?",
  mem_used_bytes: "n?",
  mem_total_bytes: "n?",
  tokens: "n+",
  input_tokens: "n+",
  output_tokens: "n+",
  cache_tokens: "n+",
  usd: "n+",
  samples: roundNonNeg,
});
export type HardwareSeriesPoint = ReturnType<typeof readSeriesPointFields> & { at_ms: number };

const readHardwareSummary = wObj({
  current_cpu_pct: "n?",
  avg_cpu_pct: "n?",
  peak_cpu_pct: "n?",
  current_mem_used_pct: "n?",
  avg_mem_used_pct: "n?",
  peak_mem_used_pct: "n?",
  total_tokens: "n+",
  input_tokens: "n+",
  output_tokens: "n+",
  cache_tokens: "n+",
  total_usd: "n+",
  live_nodes: roundNonNeg,
  total_nodes: roundNonNeg,
  standby_nodes: roundNonNeg,
  total_cores: roundNonNeg,
  total_mem_bytes: "n+",
  used_mem_bytes: "n+",
  total_disk_bytes: "n+",
  free_disk_bytes: "n+",
});

export function normalizeHardware(raw: unknown) {
  const root = obj(raw);
  if (!root || !Array.isArray(root.nodes) || !Array.isArray(root.series)) {
    throw new Error("not a valid hardware telemetry payload");
  }
  const nodes: HardwareNode[] = root.nodes.map((item) => {
    const n = obj(item);
    const name = txt(n?.name);
    if (!n || !name) {
      throw new Error("not a valid hardware telemetry payload: malformed node entry");
    }
    return { name, ...readHardwareNodeFields(n) };
  });
  const series: HardwareSeriesPoint[] = root.series.map((item) => {
    const pt = obj(item);
    const atMs = num(pt?.at_ms);
    if (!pt || atMs === null) {
      throw new Error("not a valid hardware telemetry payload: malformed series entry");
    }
    return { at_ms: atMs, ...readSeriesPointFields(pt) };
  });
  if (root.summary !== undefined && !obj(root.summary)) {
    throw new Error("not a valid hardware telemetry payload: malformed summary");
  }
  return {
    generated_at_ms: num(root.generated_at_ms),
    window: readEnum(txt(root.window), HARDWARE_WINDOWS, "24h"),
    since_ms: num(root.since_ms) ?? series[0]?.at_ms ?? 0,
    until_ms: num(root.until_ms) ?? series[series.length - 1]?.at_ms ?? 0,
    step_ms: num(root.step_ms) ?? 60_000,
    selected_node: txt(root.selected_node),
    tokens_scope: (root.tokens_scope === "node" ? "node" : "fleet") as "fleet" | "node",
    summary: readHardwareSummary(root.summary),
    nodes,
    series,
  };
}
export type HardwareResponse = ReturnType<typeof normalizeHardware>;

export const fetchHardware = (
  signal: AbortSignal,
  window: HardwareWindow = "24h",
  node: string | null = null,
): Promise<HardwareResponse> => readApi(hardwareUrl(window, node), signal, normalizeHardware);
export const peekHardware = (
  window: HardwareWindow = "24h",
  node: string | null = null,
): HardwareResponse | null => peekApi(hardwareUrl(window, node), normalizeHardware);

export function formatCompactTokens(tokens: number | null | undefined): string {
  if (tokens == null || !Number.isFinite(tokens) || tokens < 0) return "—";
  if (tokens === 0) return "0";
  if (tokens < 1_000) return String(Math.round(tokens));
  for (const [div, suf] of [
    [1_000, "K"],
    [1_000_000, "M"],
  ] as const) {
    if (tokens < div * 1_000) {
      const scaled = tokens / div;
      return scaled < 10 ? `${scaled.toFixed(1)}${suf}` : `${Math.round(scaled)}${suf}`;
    }
  }
  return `${(tokens / 1_000_000_000).toFixed(1)}B`;
}

export function formatMemBytes(bytes: number | null | undefined): string {
  if (bytes == null || !Number.isFinite(bytes) || bytes < 0) return "—";
  const gib = bytes / 1024 ** 3;
  if (gib < 1) return `${Math.round(bytes / 1024 ** 2)}M`;
  if (gib >= 1024) return `${(gib / 1024).toFixed(1)}T`;
  return gib < 10 ? `${gib.toFixed(1)}G` : `${Math.round(gib)}G`;
}

export function formatBucketLabel(atMs: number, window: HardwareWindow): string {
  if (!Number.isFinite(atMs)) return "";
  const d = new Date(atMs);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return window === "7d" ? `${d.getMonth() + 1}/${d.getDate()} ${hh}:00` : `${hh}:${mm}`;
}

export type TelemetryPhase = "empty" | "warming" | "ready";
export interface TelemetryCoverage {
  phase: TelemetryPhase;
  sampledBuckets: number;
  totalSamples: number;
  hasCpu: boolean;
  hasMem: boolean;
  hasTokens: boolean;
  maxTokens: number;
}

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
  const phase: TelemetryPhase =
    sampledBuckets === 0 ? "empty" : sampledBuckets <= 2 ? "warming" : "ready";
  return { phase, sampledBuckets, totalSamples, hasCpu, hasMem, hasTokens: maxTokens > 0, maxTokens };
}

export function isolatedIndices(
  series: readonly HardwareSeriesPoint[],
  pick: (pt: HardwareSeriesPoint) => number | null,
): number[] {
  const out: number[] = [];
  for (let i = 0; i < series.length; i += 1) {
    if (
      pick(series[i]!) !== null &&
      (i === 0 || pick(series[i - 1]!) === null) &&
      (i === series.length - 1 || pick(series[i + 1]!) === null)
    ) {
      out.push(i);
    }
  }
  return out;
}

export function nearestBucket(series: readonly HardwareSeriesPoint[], atMs: number): number {
  if (series.length === 0 || !Number.isFinite(atMs)) return -1;
  let lo = 0;
  let hi = series.length - 1;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (series[mid]!.at_ms < atMs) lo = mid + 1;
    else hi = mid;
  }
  return lo > 0 && atMs - series[lo - 1]!.at_ms < series[lo]!.at_ms - atMs ? lo - 1 : lo;
}

export type DiskSpace =
  | { kind: "free"; free_bytes: number; total_bytes: number | null }
  | { kind: "total"; total_bytes: number }
  | null;

export const diskSpace = (freeBytes: number | null, totalBytes: number | null): DiskSpace =>
  freeBytes !== null
    ? { kind: "free", free_bytes: freeBytes, total_bytes: totalBytes }
    : totalBytes !== null
      ? { kind: "total", total_bytes: totalBytes }
      : null;

export const usedOfTotalText = (usedBytes: number | null, totalBytes: number | null): string =>
  totalBytes === null
    ? usedBytes === null
      ? "—"
      : formatMemBytes(usedBytes)
    : usedBytes === null
      ? formatMemBytes(totalBytes)
      : `${formatMemBytes(usedBytes)} / ${formatMemBytes(totalBytes)}`;

export interface PctAxisScale {
  max: number;
  ticks: readonly number[];
  over100: boolean;
}

export function pctAxisScale(
  series: readonly HardwareSeriesPoint[],
  visible: { cpu: boolean; mem: boolean } = { cpu: true, mem: true },
): PctAxisScale {
  let maxPct = 0;
  for (const pt of series) {
    if (visible.cpu && pt.cpu_pct !== null && Number.isFinite(pt.cpu_pct) && pt.cpu_pct > maxPct) {
      maxPct = pt.cpu_pct;
    }
    if (
      visible.mem &&
      pt.mem_used_pct !== null &&
      Number.isFinite(pt.mem_used_pct) &&
      pt.mem_used_pct > maxPct
    ) {
      maxPct = pt.mem_used_pct;
    }
  }
  if (maxPct <= 100) return { max: 100, ticks: [0, 25, 50, 75, 100], over100: false };
  const max = Math.ceil(maxPct / 50) * 50;
  const intervals = max % 150 === 0 && max <= 300 ? 3 : max % 4 === 0 ? 4 : max % 3 === 0 ? 3 : 5;
  return {
    max,
    ticks: Array.from({ length: intervals + 1 }, (_, i) => (i * max) / intervals),
    over100: true,
  };
}
