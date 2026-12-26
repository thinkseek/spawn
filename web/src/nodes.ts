import {
  readEnum,
  readObjectOrNull as object,
  readOptionalNumber as number,
  readOptionalText as text,
  readTrimmedText as trimmedText,
  type JsonObject,
} from "./wire.ts";

export type NodeState = "live" | "lost" | "drained" | "standby";
export type NodeTransport = "ssh" | "tcp" | "udp";
export type NodeMode = "direct" | "relay" | "hole_punch";
export type RolloutReason = "fetch_failed" | "verify_failed" | "crash_loop" | "no_beat";
export type RolloutTone = "ok" | "info" | "bad" | "warn";

export type NodeRollout =
  | { state: "current"; tag: string }
  | { state: "upgrading"; seq: number; tag: string | null; build_sha: string }
  | { state: "rolled_back"; seq: number; tag: string; build_sha: string; reason: RolloutReason }
  | { state: "behind"; tag: string };

export interface NodePower {
  on_ac: boolean;
  battery_pct: number | null;
  charging: boolean;
  remaining_mins: number | null;
}

export type GuardianFallbackReason =
  | "api_error"
  | "rate_limited"
  | "quota_exhausted"
  | "auth_error"
  | "launch_failed"
  | "process_crashed";

export interface NodeGuardian {
  enabled: boolean;
  state: string;
  mode: string | null;
  live: boolean;
  agent_id: string | null;
  session_id: string | null;
  terminal: string | null;
  terminal_local: string | null;
  engine: string | null;
  model: string | null;
  primary_engine: string | null;
  primary_model: string | null;
  fallback: boolean;
  fallback_reason: GuardianFallbackReason | null;
  switches: number;
  pool_size: number | null;
  healthy_candidates: number | null;
  candidates: string[] | null;
  pid: number | null;
  restarts: number;
  last_error: string | null;
  activity: string | null;
  screen_preview: string[] | null;
  updated_at_ms: number | null;
  source: string | null;
}

const FALLBACK_REASONS: readonly GuardianFallbackReason[] = [
  "api_error",
  "rate_limited",
  "quota_exhausted",
  "auth_error",
  "launch_failed",
  "process_crashed",
];

function previewLinesOf(raw: unknown): string[] | null {
  if (!Array.isArray(raw)) return null;
  const lines = raw.filter((line): line is string => typeof line === "string" && line.trim() !== "");
  return lines.length > 0 ? lines : null;
}

export function guardianOf(raw: unknown): NodeGuardian | null {
  const g = object(raw);
  if (!g) return null;
  const state = trimmedText(g.state);
  if (!state && g.enabled !== true && !trimmedText(g.terminal) && !trimmedText(g.terminal_local)) return null;
  const effectiveState = state ?? (g.live === true ? "running" : "stopped");
  const live =
    typeof g.live === "boolean"
      ? g.live
      : effectiveState === "live" ||
        effectiveState === "running" ||
        effectiveState === "working" ||
        effectiveState === "idle";
  const restarts = number(g.restarts);
  const switches = number(g.switches);
  const rawReason = trimmedText(g.fallback_reason);
  const fallbackReason =
    rawReason && (FALLBACK_REASONS as readonly string[]).includes(rawReason)
      ? (rawReason as GuardianFallbackReason)
      : null;
  return {
    enabled: g.enabled === true || live,
    state: effectiveState,
    mode: trimmedText(g.mode),
    live,
    agent_id: trimmedText(g.agent_id),
    session_id: trimmedText(g.session_id),
    terminal: trimmedText(g.terminal),
    terminal_local: trimmedText(g.terminal_local),
    engine: trimmedText(g.engine),
    model: trimmedText(g.model),
    primary_engine: trimmedText(g.primary_engine),
    primary_model: trimmedText(g.primary_model),
    fallback: g.fallback === true,
    fallback_reason: fallbackReason,
    switches: switches !== null && switches >= 0 ? Math.floor(switches) : 0,
    pool_size: number(g.pool_size),
    healthy_candidates: number(g.healthy_candidates),
    candidates: previewLinesOf(g.candidates),
    pid: number(g.pid),
    restarts: restarts !== null && restarts >= 0 ? Math.floor(restarts) : 0,
    last_error: trimmedText(g.last_error),
    activity: trimmedText(g.activity),
    screen_preview: previewLinesOf(g.screen_preview),
    updated_at_ms: number(g.updated_at_ms),
    source: trimmedText(g.source),
  };
}

const STATES: readonly NodeState[] = ["live", "lost", "drained", "standby"];
const TRANSPORTS: readonly NodeTransport[] = ["ssh", "tcp", "udp"];
const MODES: readonly NodeMode[] = ["direct", "relay", "hole_punch"];

function normalizeNodeState(node: JsonObject): NodeState | null {
  if (typeof node.state !== "string") return null;
  if ((STATES as readonly string[]).includes(node.state)) return node.state as NodeState;
  const [base, ...flags] = node.state.split(",");
  if (!flags.every((f) => f === "drained" || f === "degraded")) return null;
  if (base === "standby" || (base === "lost" && (flags.includes("drained") || node.drained === true))) {
    return "standby";
  }
  if (base === "lost") return "lost";
  return base === "active"
    ? flags.includes("drained") || node.drained === true
      ? "drained"
      : "live"
    : null;
}

export function cpuLimit(cpuMax: unknown): number | null {
  const words = typeof cpuMax === "string" ? cpuMax.trim().split(/\s+/) : [];
  const quota = Number(words[0]);
  const period = Number(words[1]);
  return words.length === 2 && quota > 0 && period > 0
    ? Math.round((quota / period) * 10) / 10
    : null;
}

export function gpuText(gpu: unknown): string | null {
  if (typeof gpu === "string") return trimmedText(gpu);
  const first = Array.isArray(gpu) ? object(gpu[0]) : null;
  const name = trimmedText(first?.name)?.replace(/^NVIDIA\s+(GeForce\s+)?/, "");
  if (!name) return null;
  const mb = number(first?.memory_mb);
  return mb === null ? name : `${name} ${Math.round(mb / 1024)}G`;
}

export function powerOf(raw: unknown): NodePower | null {
  const p = object(raw);
  if (!p || typeof p.on_ac !== "boolean") return null;
  const pct = number(p.battery_pct);
  const mins = number(p.remaining_mins);
  return {
    on_ac: p.on_ac,
    battery_pct: pct === null ? null : Math.max(0, Math.min(100, Math.round(pct))),
    charging: p.charging === true,
    remaining_mins: mins === null || mins < 0 ? null : Math.round(mins),
  };
}

function normalizeNodeRow(entry: unknown) {
  const node = object(entry);
  const name = text(node?.name);
  const state = node ? normalizeNodeState(node) : null;
  if (!node || name === null || state === null) return null;
  const beat = object(node.heartbeat);
  const total = number(node.mem_total);
  const max = number(node.mem_max);
  const memBytes = total !== null && max !== null ? Math.min(total, max) : total;
  const cores = number(node.cores);
  const memAvailableBytes = number(beat?.mem_available) ?? number(node.mem_available);
  const load1 = number(beat?.load1) ?? number(node.load1);
  const memUsedBytes =
    number(node.mem_used_bytes) ??
    (memBytes !== null && memAvailableBytes !== null ? Math.max(0, memBytes - memAvailableBytes) : null);
  const memUsedPct =
    number(node.mem_used_pct) ??
    (memBytes !== null && memBytes > 0 && memUsedBytes !== null
      ? Math.round((memUsedBytes / memBytes) * 1000) / 10
      : null);
  const cpuPct =
    number(node.cpu_pct) ??
    (load1 !== null && cores !== null && cores > 0 ? Math.round((load1 / cores) * 1000) / 10 : null);
  const via = Array.isArray(node.via) ? node.via.filter((h): h is string => text(h) !== null) : [];
  return {
    name,
    state,
    arch: text(node.arch),
    os: text(node.os),
    labels: Array.isArray(node.labels) ? node.labels.filter((l): l is string => text(l) !== null) : [],
    cores,
    cpu_limit: cpuLimit(node.cpu_max),
    mem_bytes: memBytes,
    mem_available_bytes: memAvailableBytes,
    mem_used_bytes: memUsedBytes,
    mem_used_pct: memUsedPct,
    disk_total_bytes: number(node.disk_total),
    disk_free_bytes: number(beat?.disk_free) ?? number(node.disk_free),
    load1,
    cpu_pct: cpuPct,
    tmpfs_free_mb: number(beat?.tmpfs_free_mb) ?? number(node.tmpfs_free_mb),
    tmpfs_total_mb: number(beat?.tmpfs_total_mb) ?? number(node.tmpfs_total_mb),
    gpu: gpuText(node.gpu),
    sampled_ms: number(beat?.at_ms) ?? number(node.last_beat_ms),
    lost_since_ms: number(node.lost_since_ms),
    transport: readEnum(node.transport, TRANSPORTS, "ssh"),
    mode: readEnum(node.mode, MODES, via.length ? "relay" : "direct"),
    via,
    power: powerOf(node.power),
    low_battery_drain: node.low_battery_drain === true,
    effective_drained: node.effective_drained === true || node.drained === true || state === "drained",
    schedulable: typeof node.schedulable === "boolean" ? node.schedulable : null,
    build_sha: trimmedText(node.build_sha) ?? trimmedText(beat?.build_sha),
    node_version: trimmedText(node.node_version) ?? trimmedText(beat?.node_version),
    rollout: rolloutOf(node.rollout),
    guardian: guardianOf(node.guardian),
  };
}
export type NodeRow = NonNullable<ReturnType<typeof normalizeNodeRow>>;

export function normalizeNodeList(raw: unknown): NodeRow[] {
  if (!Array.isArray(raw)) return [];
  return raw
    .map(normalizeNodeRow)
    .filter((r): r is NodeRow => r !== null)
    .sort((a, b) => a.name.localeCompare(b.name));
}

export function normalizeNodes(raw: unknown): NodeRow[] {
  const nodes = object(raw)?.nodes;
  if (!Array.isArray(nodes)) throw new Error("not a list of nodes");
  return normalizeNodeList(nodes);
}

export function powerText(row: Pick<NodeRow, "power">): string | null {
  const p = row.power;
  if (!p) return null;
  const words = [p.on_ac ? "AC" : "battery"];
  if (p.battery_pct !== null) words.push(`${p.battery_pct}%`);
  if (p.charging) words.push("charging");
  else if (!p.on_ac) words.push("discharging");
  if (p.remaining_mins !== null) {
    words.push(`${Math.floor(p.remaining_mins / 60)}h${String(p.remaining_mins % 60).padStart(2, "0")}m`);
  }
  return words.join(" ");
}

export const shortBuildSha = (sha: string | null | undefined, length = 8): string | null => {
  const full = trimmedText(sha);
  return full === null ? null : full.slice(0, Math.max(1, length));
};

export const nodeVersionText = (row: Pick<NodeRow, "node_version">): string | null => {
  const version = trimmedText(row.node_version);
  return version === null ? null : /^\d/.test(version) ? `v${version}` : version;
};

const ROLLOUT_REASONS: Record<RolloutReason, string> = {
  fetch_failed: "fetch failed",
  verify_failed: "verify failed",
  crash_loop: "crash loop",
  no_beat: "no beat within 120 s",
};
export const rolloutReasonText = (reason: RolloutReason): string => ROLLOUT_REASONS[reason];

const LOWER_HEX_SHA_7_TO_64 = /^[0-9a-f]{7,64}$/;
const ROLLOUT_TAG_GRAMMAR = /^(?!v$)v?[A-Za-z0-9._-]{1,64}$/;
const rolloutTag = (v: unknown): string | null =>
  typeof v === "string" && ROLLOUT_TAG_GRAMMAR.test(v) ? v : null;
const rolloutSeq = (v: unknown): number | null =>
  typeof v === "number" && Number.isInteger(v) && v >= 1 && v <= Number.MAX_SAFE_INTEGER ? v : null;
const rolloutSha = (v: unknown): string | null =>
  typeof v === "string" && LOWER_HEX_SHA_7_TO_64.test(v) ? v : null;

export function rolloutOf(raw: unknown): NodeRollout | null {
  const r = object(raw);
  if (!r || typeof r.state !== "string") return null;
  if (r.state === "current" || r.state === "behind") {
    const tag = rolloutTag(r.tag);
    return tag === null ? null : { state: r.state, tag };
  }
  if (r.state === "upgrading") {
    const seq = rolloutSeq(r.seq);
    const build_sha = rolloutSha(r.build_sha);
    if (seq === null || build_sha === null) return null;
    if (r.tag === null) return { state: "upgrading", seq, tag: null, build_sha };
    const tag = rolloutTag(r.tag);
    return tag === null ? null : { state: "upgrading", seq, tag, build_sha };
  }
  if (r.state === "rolled_back") {
    const seq = rolloutSeq(r.seq);
    const build_sha = rolloutSha(r.build_sha);
    const tag = rolloutTag(r.tag);
    const reason =
      typeof r.reason === "string" && r.reason in ROLLOUT_REASONS
        ? (r.reason as RolloutReason)
        : null;
    return seq !== null && build_sha !== null && tag !== null && reason !== null
      ? { state: "rolled_back", seq, tag, build_sha, reason }
      : null;
  }
  return null;
}

export function rolloutText(rollout: NodeRollout): string {
  switch (rollout.state) {
    case "current":
      return "current";
    case "behind":
      return "behind";
    case "upgrading":
      return `upgrading to ${rollout.tag ?? rollout.build_sha.slice(0, 12)}`;
    case "rolled_back":
      return `rolled back from ${rollout.tag}: ${rolloutReasonText(rollout.reason)}`;
  }
}

export const rolloutTone = (rollout: NodeRollout): RolloutTone =>
  rollout.state === "current"
    ? "ok"
    : rollout.state === "upgrading"
      ? "info"
      : rollout.state === "rolled_back"
        ? "bad"
        : "warn";
