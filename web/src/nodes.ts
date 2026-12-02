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
  os: string | null;
  labels: string[];
  cores: number | null;
  /** The cgroup's CPU limit in cores (`cpu.max` quota / period); null when none. */
  cpu_limit: number | null;
  /** MemTotal, or the cgroup's memory.max when it is lower. */
  mem_bytes: number | null;
  mem_available_bytes: number | null;
  mem_used_bytes: number | null;
  mem_used_pct: number | null;
  disk_total_bytes: number | null;
  /** Free disk of the node user's $HOME: the latest heartbeat's, else the join's. */
  disk_free_bytes: number | null;
  load1: number | null;
  cpu_pct: number | null;
  tmpfs_free_mb: number | null;
  tmpfs_total_mb: number | null;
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
  /** Issue #350 rollout verdict against the active fleet release; null when
   * no release is armed or the server projection is absent/malformed. */
  rollout: NodeRollout | null;
}

/** Issue #350: the closed rollout ADT mirrored from
 * `crates/spawn-cli/src/nodes/rollout.rs` (the server's `rollout` JSON
 * object). The exact human wording is a contract shared with
 * `spawn node list`; the web derives it itself via {@link rolloutText}. */
export type RolloutState = "current" | "upgrading" | "rolled_back" | "behind";

/** Closed failure vocabulary for a rolled-back upgrade (proto validation). */
export type RolloutReason = "fetch_failed" | "verify_failed" | "crash_loop" | "no_beat";

export type NodeRollout =
  | { state: "current"; tag: string }
  | { state: "upgrading"; seq: number; tag: string | null; build_sha: string }
  | {
      state: "rolled_back";
      seq: number;
      tag: string;
      build_sha: string;
      reason: RolloutReason;
    }
  | { state: "behind"; tag: string };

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
      (load1 !== null && cores !== null && cores > 0
        ? Math.round((load1 / cores) * 1000) / 10
        : null);
    const labels = Array.isArray(node.labels)
      ? node.labels.filter((l): l is string => text(l) !== null)
      : [];
    rows.push({
      name,
      state,
      arch: text(node.arch),
      os: text(node.os),
      labels,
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
      ...reach(node),
      power: powerOf(node.power),
      low_battery_drain: node.low_battery_drain === true,
      effective_drained: node.effective_drained === true || node.drained === true || state === "drained",
      schedulable: typeof node.schedulable === "boolean" ? node.schedulable : null,
      build_sha: trimmedText(node.build_sha) ?? trimmedText(beat?.build_sha),
      node_version: trimmedText(node.node_version) ?? trimmedText(beat?.node_version),
      rollout: rolloutOf(node.rollout),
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
      arch: row.arch ?? peer.arch,
      os: row.os ?? peer.os,
      labels: row.labels.length > 0 ? row.labels : peer.labels,
      cores: row.cores ?? peer.cores,
      mem_bytes: row.mem_bytes ?? peer.mem_bytes,
      mem_available_bytes: row.mem_available_bytes ?? peer.mem_available_bytes,
      mem_used_bytes: row.mem_used_bytes ?? peer.mem_used_bytes,
      mem_used_pct: row.mem_used_pct ?? peer.mem_used_pct,
      disk_total_bytes: row.disk_total_bytes ?? peer.disk_total_bytes,
      disk_free_bytes: row.disk_free_bytes ?? peer.disk_free_bytes,
      load1: row.load1 ?? peer.load1,
      cpu_pct: row.cpu_pct ?? peer.cpu_pct,
      tmpfs_free_mb: row.tmpfs_free_mb ?? peer.tmpfs_free_mb,
      tmpfs_total_mb: row.tmpfs_total_mb ?? peer.tmpfs_total_mb,
      build_sha: row.build_sha ?? peer.build_sha,
      node_version: row.node_version ?? peer.node_version,
      rollout: row.rollout ?? peer.rollout,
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

const ROLLOUT_REASONS: readonly RolloutReason[] = [
  "fetch_failed",
  "verify_failed",
  "crash_loop",
  "no_beat",
];

/** The closed reason vocabulary's human wording, byte-identical to the Rust
 * `NodeUpgradeReason::human` in `spawn-postgres` (the `no_beat` wording is
 * the mandated `no beat within 120 s`). */
export function rolloutReasonText(reason: RolloutReason): string {
  switch (reason) {
    case "fetch_failed":
      return "fetch failed";
    case "verify_failed":
      return "verify failed";
    case "crash_loop":
      return "crash loop";
    case "no_beat":
      return "no beat within 120 s";
  }
}

const LOWER_HEX_SHA_7_TO_64 = /^[0-9a-f]{7,64}$/;

/** Release tag grammar, aligned with the R3 SQL CHECK on
 * `spawn_node_release.tag` (`tag <> 'v' and tag ~ '^v?[A-Za-z0-9._-]{1,64}$'`)
 * and the Rust `valid_tag`/`is_release_tag` (strip exactly one optional
 * leading lowercase `v`, then 1..=64 chars from `[A-Za-z0-9._-]`). The
 * bare literal `"v"` is rejected by all three: the plain regex alone
 * accepts it by backtracking (the optional `v?` matches empty and the body
 * class consumes the `v`), hence the `(?!v$)` guard here and the explicit
 * `tag <> 'v'` in SQL. Whitespace, control characters, `/`, `\\`, `!` and
 * overlong tags fail closed. The RAW value is tested (the `text()` helper
 * does not trim), so `"v0.7.0\n"` or `"v0.7.0 "` is rejected instead of
 * being silently normalized into a chip label. */
const ROLLOUT_TAG_GRAMMAR = /^(?!v$)v?[A-Za-z0-9._-]{1,64}$/;

function rolloutTag(value: unknown): string | null {
  return typeof value === "string" && ROLLOUT_TAG_GRAMMAR.test(value) ? value : null;
}

/** A validated upgrade sequence ordinal: the Rust ledger/proto bound is
 * `1..=9007199254740991`, exactly the JavaScript safe-integer range. */
function rolloutSeq(value: unknown): number | null {
  return typeof value === "number" &&
    Number.isInteger(value) &&
    value >= 1 &&
    value <= Number.MAX_SAFE_INTEGER
    ? value
    : null;
}

/** Strictly parse the server's `rollout` object into the closed ADT.
 * Anything unknown or malformed yields `null` so a bad projection can never
 * break a node card; the server's own `text` field is deliberately ignored
 * because the web derives the contract wording from the ADT. */
export function rolloutOf(raw: unknown): NodeRollout | null {
  const r = object(raw);
  if (!r || typeof r.state !== "string") return null;
  switch (r.state) {
    case "current": {
      const tag = rolloutTag(r.tag);
      return tag === null ? null : { state: "current", tag };
    }
    case "behind": {
      const tag = rolloutTag(r.tag);
      return tag === null ? null : { state: "behind", tag };
    }
    case "upgrading": {
      const seq = rolloutSeq(r.seq);
      const buildSha =
        typeof r.build_sha === "string" && LOWER_HEX_SHA_7_TO_64.test(r.build_sha)
          ? r.build_sha
          : null;
      if (seq === null || buildSha === null) return null;
      // `tag` is either the active release tag or JSON null for a stale-seq
      // block whose target is named by its 12-char build prefix.
      if (r.tag === null) return { state: "upgrading", seq, tag: null, build_sha: buildSha };
      const tag = rolloutTag(r.tag);
      return tag === null ? null : { state: "upgrading", seq, tag, build_sha: buildSha };
    }
    case "rolled_back": {
      const seq = rolloutSeq(r.seq);
      const buildSha =
        typeof r.build_sha === "string" && LOWER_HEX_SHA_7_TO_64.test(r.build_sha)
          ? r.build_sha
          : null;
      const tag = rolloutTag(r.tag);
      const reason = ROLLOUT_REASONS.includes(r.reason as RolloutReason)
        ? (r.reason as RolloutReason)
        : null;
      if (seq === null || buildSha === null || tag === null || reason === null) return null;
      return { state: "rolled_back", seq, tag, build_sha: buildSha, reason };
    }
    default:
      return null;
  }
}

/** The exact one-line rollout wording, mirroring `rollout_text` in
 * `crates/spawn-cli/src/nodes/rollout.rs`:
 * `current` · `upgrading to <tag|12-hex>` ·
 * `rolled back from <tag>: <reason>` · `behind`. */
export function rolloutText(rollout: NodeRollout): string {
  switch (rollout.state) {
    case "current":
      return "current";
    case "behind":
      return "behind";
    case "upgrading":
      return rollout.tag !== null
        ? `upgrading to ${rollout.tag}`
        : `upgrading to ${rollout.build_sha.slice(0, 12)}`;
    case "rolled_back":
      return `rolled back from ${rollout.tag}: ${rolloutReasonText(rollout.reason)}`;
  }
}

/** Visual tone for a rollout chip: healthy current, in-flight upgrade
 * (info/pulse), failed rollback (destructive), waiting behind (warning). */
export type RolloutTone = "ok" | "info" | "bad" | "warn";

export function rolloutTone(rollout: NodeRollout): RolloutTone {
  switch (rollout.state) {
    case "current":
      return "ok";
    case "upgrading":
      return "info";
    case "rolled_back":
      return "bad";
    case "behind":
      return "warn";
  }
}
