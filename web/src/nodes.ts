// The nodes Spawn may use (multi-host P1, `GET /api/nodes`): one compact
// row per node on the Fleet page. The server says each node's `state`; a
// value it could not read stays null, nothing here guesses one.
//
// Pure (no imports), tested in web/test/nodes.test.ts.

export type NodeState = "live" | "lost" | "drained";
/** How the primary reaches a node (issue #85): ssh, or the node's own
 * `spawn node serve` over tcp or udp. */
export type NodeTransport = "ssh" | "tcp" | "udp";
/** How that path was made: straight, through relays, or a hole the node punched. */
export type NodeMode = "direct" | "relay" | "hole_punch";

export interface NodeRow {
  name: string;
  state: NodeState;
  arch: string | null;
  cores: number | null;
  /** The cgroup's CPU limit in cores (`cpu.max` quota / period); null when none. */
  cpu_limit: number | null;
  /** MemTotal, or the cgroup's memory.max when it is lower (v1: spec.resources_total.mem_mb). */
  mem_bytes: number | null;
  /** Live available memory in bytes (v1: beat.mem_available_mb; P1: heartbeat.mem_available); null when unsent. */
  mem_available_bytes: number | null;
  /** Free disk of the node user's $HOME (or live beat disk_free_mb); null when unsent. */
  disk_free_bytes: number | null;
  /** Total configured disk capacity in bytes (v1: spec.resources_total.disk_mb); null when unsent. */
  disk_total_bytes: number | null;
  /** Free ephemeral tmpfs budget in bytes (v1: beat.tmpfs_budget_mb.free); null when unsent. */
  tmpfs_free_bytes: number | null;
  /** Total ephemeral tmpfs budget in bytes (v1: beat/spec tmpfs_budget_mb); null when unsent. */
  tmpfs_total_bytes: number | null;
  /** The first GPU's name and memory, e.g. "RTX 4070 Ti SUPER 16G"; null without one. */
  gpu: string | null;
  /** When the latest heartbeat was sampled (every ten minutes while it answers). */
  sampled_ms: number | null;
  /** When it was recorded lost; null unless it is. */
  lost_since_ms: number | null;
  /** ssh for a join that says none (every join before issue #85). */
  transport: NodeTransport;
  /** relay with hops, direct without, when the join says none. */
  mode: NodeMode;
  /** The hops from the primary to the node, in order; [] for none. */
  via: string[];
  /** Its power (issue #91): null for a node with no battery and no AC
   * sensor (a desktop, a VM), or one too old to say. */
  power: NodePower | null;
  /** On battery at or under the low-battery threshold: soft-drained until
   * plugged in, its `state` and the owner's drain untouched. */
  low_battery_drain: boolean;
  /** Drained by the owner, or soft-drained. */
  effective_drained: boolean;
  /** Whether work may be placed on it; null from a server that does not say. */
  schedulable: boolean | null;
  /** Commit SHA the node daemon was built at (PR #196 / spawn-node #9); null when absent. */
  build_sha: string | null;
  /** Node daemon version (PR #196 / spawn-node #9); null when absent. */
  node_version: string | null;
}

/** Short/full pair for rendering a node's `build_sha` monospace badge with full SHA tooltip. */
export interface BuildShaBadge {
  short: string;
  full: string;
}

/** A node's power, as its probes read it (crate nodes/power.rs). */
export interface NodePower {
  on_ac: boolean;
  battery_pct: number | null;
  charging: boolean;
  remaining_mins: number | null;
}

type JsonObject = Record<string, unknown>;

const object = (value: unknown): JsonObject | null =>
  value !== null && typeof value === "object" && !Array.isArray(value) ? (value as JsonObject) : null;

const number = (value: unknown): number | null =>
  typeof value === "number" && Number.isFinite(value) ? value : null;

const text = (value: unknown): string | null => (typeof value === "string" && value !== "" ? value : null);

const trimmedText = (value: unknown): string | null => {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  return trimmed !== "" ? trimmed : null;
};

const STATES: readonly string[] = ["live", "lost", "drained"];
const TRANSPORTS: readonly string[] = ["ssh", "tcp", "udp"];
const MODES: readonly string[] = ["direct", "relay", "hole_punch"];

/** Normalize either P1 node states (`live`, `lost`, `drained`) or v1 node states
 * (`active`, `active,drained`, `active,degraded`, `lost`, `lost,drained`, ...) into a
 * `NodeState`; returns null for unknown or revoked states so callers drop them. */
function normalizeNodeState(node: JsonObject): NodeState | null {
  if (typeof node.state !== "string") return null;
  if (STATES.includes(node.state)) return node.state as NodeState;
  const [base, ...flags] = node.state.split(",");
  if (!flags.every((flag) => flag === "drained" || flag === "degraded")) return null;
  if (base === "lost") return "lost";
  if (base === "active") return flags.includes("drained") || node.drained === true ? "drained" : "live";
  return null;
}

/** A node's hops: the names of a list, anything else dropped. */
function hops(via: unknown): string[] {
  return Array.isArray(via) ? via.filter((hop): hop is string => text(hop) !== null) : [];
}

/** `cpu.max` (`<quota> <period>` or `max <period>`) as cores; null for no limit. */
export function cpuLimit(cpuMax: unknown): number | null {
  const words = typeof cpuMax === "string" ? cpuMax.trim().split(/\s+/) : [];
  const quota = Number(words[0]);
  const period = Number(words[1]);
  if (words.length !== 2 || !(quota > 0) || !(period > 0)) return null;
  return Math.round((quota / period) * 10) / 10;
}

function gpuText(gpu: unknown): string | null {
  const first = Array.isArray(gpu) ? object(gpu[0]) : null;
  const name = text(first?.name)?.replace(/^NVIDIA\s+(GeForce\s+)?/, "");
  if (!name) return null;
  const mb = number(first?.memory_mb);
  return mb === null ? name : `${name} ${Math.round(mb / 1024)}G`;
}

const MIB = 1024 * 1024;
const ARCH_LABELS = new Set(["x86_64", "aarch64", "arm64"]);

function inferArchFromLabels(labels: unknown): string | null {
  if (!Array.isArray(labels)) return null;
  for (const label of labels) {
    if (typeof label === "string" && ARCH_LABELS.has(label)) return label;
  }
  return null;
}

/** Normalize an array of node payloads (from `/api/nodes` or `/api/fleet`),
 * sorted by name. Returns `[]` when `raw` is not an array; entries without a
 * name or a known state are dropped. */
export function normalizeNodeList(raw: unknown): NodeRow[] {
  if (!Array.isArray(raw)) return [];
  const rows: NodeRow[] = [];
  for (const entry of raw) {
    const node = object(entry);
    const name = text(node?.name);
    const state = node ? normalizeNodeState(node) : null;
    if (!node || name === null || state === null) continue;
    const beat = object(node.heartbeat);
    const spec = object(node.spec);
    const resTotal = object(spec?.resources_total);
    const beatTmpfs = object(beat?.tmpfs_budget_mb) ?? object(node.tmpfs_budget_mb);

    const total = number(node.mem_total);
    const max = number(node.mem_max);
    const specMemMb = number(resTotal?.mem_mb);
    const mem_bytes =
      total !== null && max !== null
        ? Math.min(total, max)
        : (total ?? (specMemMb !== null ? specMemMb * MIB : null));

    const memAvailMb = number(beat?.mem_available_mb) ?? number(node.mem_available_mb);
    const mem_available_bytes =
      number(beat?.mem_available) ??
      number(node.mem_available) ??
      (memAvailMb !== null ? memAvailMb * MIB : null);

    const diskFreeMb = number(beat?.disk_free_mb) ?? number(node.disk_free_mb);
    const disk_free_bytes =
      number(beat?.disk_free) ??
      number(node.disk_free) ??
      (diskFreeMb !== null ? diskFreeMb * MIB : null);

    const specDiskMb = number(resTotal?.disk_mb);
    const disk_total_bytes =
      number(node.disk_total) ?? (specDiskMb !== null ? specDiskMb * MIB : null);

    const tmpfsFreeMb = number(beatTmpfs?.free);
    const tmpfs_free_bytes =
      number(beat?.tmpfs_free) ??
      number(node.tmpfs_free) ??
      (tmpfsFreeMb !== null ? tmpfsFreeMb * MIB : null);

    const tmpfsTotalMb = number(beatTmpfs?.total) ?? number(spec?.tmpfs_budget_mb);
    const tmpfs_total_bytes =
      number(beat?.tmpfs_total) ??
      number(node.tmpfs_total) ??
      (tmpfsTotalMb !== null ? tmpfsTotalMb * MIB : null);

    rows.push({
      name,
      state,
      arch: text(node.arch) ?? inferArchFromLabels(spec?.labels),
      cores: number(node.cores) ?? number(resTotal?.cores),
      cpu_limit: cpuLimit(node.cpu_max),
      mem_bytes,
      mem_available_bytes,
      disk_free_bytes,
      disk_total_bytes,
      tmpfs_free_bytes,
      tmpfs_total_bytes,
      gpu: gpuText(node.gpu),
      sampled_ms: number(beat?.at_ms) ?? number(node.last_beat_ms),
      lost_since_ms: number(node.lost_since_ms),
      ...reach(node),
      power: powerOf(node.power),
      low_battery_drain: node.low_battery_drain === true,
      effective_drained: node.effective_drained === true || node.drained === true || state === "drained",
      schedulable: typeof node.schedulable === "boolean" ? node.schedulable : null,
      build_sha: trimmedText(node.build_sha) ?? trimmedText(beat?.build_sha),
      node_version: trimmedText(node.node_version) ?? trimmedText(beat?.node_version),
    });
  }
  return rows.sort((left, right) => left.name.localeCompare(right.name));
}

/** `/api/nodes`' answer as rows, by name. One without a name or a known
 * state is left out; an answer that is not `{nodes: [...]}` throws, so the
 * page says the read failed rather than showing no node. */
export function normalizeNodes(raw: unknown): NodeRow[] {
  const nodes = object(raw)?.nodes;
  if (!Array.isArray(nodes)) throw new Error("not a list of nodes");
  return normalizeNodeList(nodes);
}

/** Merge node rows from `/api/nodes` (`primary`) with optional `/api/fleet`
 * node payloads (`fallback`), filling absent telemetry fields by node name. */
export function mergeNodeRows(
  primary: readonly NodeRow[] | null | undefined,
  fallback: readonly NodeRow[] | null | undefined,
): NodeRow[] {
  const main = primary ?? [];
  const extra = fallback ?? [];
  if (extra.length === 0) return [...main];
  if (main.length === 0) return [...extra].sort((left, right) => left.name.localeCompare(right.name));
  const byName = new Map(extra.map((row) => [row.name, row]));
  const merged = main.map((row) => {
    const peer = byName.get(row.name);
    if (!peer) return row;
    byName.delete(row.name);
    return {
      ...row,
      cores: row.cores ?? peer.cores,
      mem_bytes: row.mem_bytes ?? peer.mem_bytes,
      mem_available_bytes: row.mem_available_bytes ?? peer.mem_available_bytes,
      disk_free_bytes: row.disk_free_bytes ?? peer.disk_free_bytes,
      disk_total_bytes: row.disk_total_bytes ?? peer.disk_total_bytes,
      tmpfs_free_bytes: row.tmpfs_free_bytes ?? peer.tmpfs_free_bytes,
      tmpfs_total_bytes: row.tmpfs_total_bytes ?? peer.tmpfs_total_bytes,
      build_sha: row.build_sha ?? peer.build_sha,
      node_version: row.node_version ?? peer.node_version,
    };
  });
  for (const remaining of byName.values()) merged.push(remaining);
  return merged.sort((left, right) => left.name.localeCompare(right.name));
}

/** A node's `power`, or null: not an object, or no `on_ac` said. */
export function powerOf(raw: unknown): NodePower | null {
  const power = object(raw);
  if (!power || typeof power.on_ac !== "boolean") return null;
  const pct = number(power.battery_pct);
  const mins = number(power.remaining_mins);
  return {
    on_ac: power.on_ac,
    battery_pct: pct === null ? null : Math.max(0, Math.min(100, Math.round(pct))),
    charging: power.charging === true,
    remaining_mins: mins === null || mins < 0 ? null : Math.round(mins),
  };
}

/** The power as `spawn node list` says it: "battery 57% discharging
 * 3h12m", "AC 100% charging", "AC"; null without a power. */
export function powerText(row: Pick<NodeRow, "power">): string | null {
  const power = row.power;
  if (!power) return null;
  const words = [power.on_ac ? "AC" : "battery"];
  if (power.battery_pct !== null) words.push(`${power.battery_pct}%`);
  if (power.charging) words.push("charging");
  else if (!power.on_ac) words.push("discharging");
  if (power.remaining_mins !== null) {
    words.push(`${Math.floor(power.remaining_mins / 60)}h${String(power.remaining_mins % 60).padStart(2, "0")}m`);
  }
  return words.join(" ");
}

/** How the power reads at a glance: "ok" on AC or charged, "low" on
 * battery in the soft drain, "draining" on battery otherwise. */
export function powerTone(row: Pick<NodeRow, "power" | "low_battery_drain">): "ok" | "draining" | "low" | null {
  if (!row.power) return null;
  if (row.low_battery_drain) return "low";
  return row.power.on_ac || row.power.charging ? "ok" : "draining";
}

/** How a node is reached, from its join; an old join's (or an unknown
 * value's) as ssh, direct, without hops, and a mode left out read from the hops. */
function reach(node: JsonObject): Pick<NodeRow, "transport" | "mode" | "via"> {
  const transport = TRANSPORTS.includes(node.transport as string) ? (node.transport as NodeTransport) : "ssh";
  const via = hops(node.via);
  const mode = MODES.includes(node.mode as string) ? (node.mode as NodeMode) : via.length ? "relay" : "direct";
  return { transport, mode, via };
}

/** The transport badge, as `spawn node list` says it: "ssh" for a direct ssh
 * node, else "tcp/relay", "udp/hole_punch". */
export function reachText(row: Pick<NodeRow, "transport" | "mode">): string {
  if (row.transport === "ssh" && row.mode === "direct") return "ssh";
  return `${row.transport}/${row.mode}`;
}

/** The hops as a row says them, "via relay-hk → edge-gw"; null without. */
export function viaText(row: Pick<NodeRow, "via">): string | null {
  return row.via.length ? `via ${row.via.join(" → ")}` : null;
}

/** Bytes as GiB, one decimal under 10 G: "12G", "7.5G"; "—" unread. */
export function gibText(bytes: number | null): string {
  if (bytes === null) return "—";
  const gib = bytes / 1024 ** 3;
  return gib < 10 ? `${gib.toFixed(1)}G` : `${Math.round(gib)}G`;
}

/** Compact capacity formatter scaling cleanly from GiB to TiB ("7.5G", "256G", "2.0T", "12T"). */
export function capacityText(bytes: number | null): string {
  if (bytes === null) return "—";
  const tib = 1024 ** 4;
  if (bytes >= tib) {
    const val = bytes / tib;
    return val < 10 ? `${val.toFixed(1)}T` : `${Math.round(val)}T`;
  }
  return gibText(bytes);
}

/** The cores as a row says them: "16", or "16 (10 allowed)" under a cgroup limit. */
export function coresText(row: Pick<NodeRow, "cores" | "cpu_limit">): string {
  if (row.cores === null) return "—";
  if (row.cpu_limit !== null && row.cpu_limit < row.cores) return `${row.cores} (${row.cpu_limit} allowed)`;
  return String(row.cores);
}

/** First `length` characters (default 8) of a node's `build_sha`; null when absent. */
export function shortBuildSha(sha: string | null | undefined, length = 8): string | null {
  const full = trimmedText(sha);
  if (full === null) return null;
  return full.slice(0, Math.max(1, length));
}

/** Short 8-char badge label and full SHA tooltip for a node's `build_sha`; null when absent. */
export function buildShaBadge(row: Pick<NodeRow, "build_sha">): BuildShaBadge | null {
  const full = trimmedText(row.build_sha);
  if (full === null) return null;
  return { short: shortBuildSha(full, 8) ?? full, full };
}

/** Formatted daemon version (`v0.1.0` for numeric semver, as-is otherwise); null when absent. */
export function nodeVersionText(row: Pick<NodeRow, "node_version">): string | null {
  const version = trimmedText(row.node_version);
  if (version === null) return null;
  return /^\d/.test(version) ? `v${version}` : version;
}
