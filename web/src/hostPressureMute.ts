// Host pressure episodes and their mutes (issue #621), pure: zero DOM /
// React imports so `node --test` runs it directly.
//
// `GET /api/hardware` gives each live node's severe pressure kinds, each with
// the start of its episode (`severe_since_ms`; null while the server's
// sampler has not seen it yet). A mute is kept on this device only and
// silences one `(node, kind)` the operator saw rendered: until that episode
// clears (`until_clear`, bound to its start, so a relapse shows again), or
// until a time (`timed`). A kind that appears later is never covered by an
// earlier mute of another kind.

import type { DiscoveredTerminal } from "./agent-runtime/types.ts";
import { readObjectOrNull as obj, readOptionalNumber as num } from "./wire.ts";

export type HostPressureKind = "memory" | "cpu" | "disk";

const KINDS: readonly HostPressureKind[] = ["memory", "cpu", "disk"];

export interface HostPressure {
  readonly kind: HostPressureKind;
  /** The episode's start; null when the server does not know it. */
  readonly severeSinceMs: number | null;
}

export type HostPressureMutePolicy =
  | { readonly kind: "until_clear"; readonly severeSinceMs: number }
  | { readonly kind: "timed"; readonly untilMs: number };

export interface HostPressureMute {
  readonly node: string;
  readonly kind: HostPressureKind;
  readonly policy: HostPressureMutePolicy;
}

/** What the operator can pick for one rendered pressure item. */
export type HostPressureMuteChoice = "until_clear" | "one_hour" | "until_tomorrow_morning";

const isKind = (v: unknown): v is HostPressureKind =>
  typeof v === "string" && (KINDS as readonly string[]).includes(v);

/** A card's `pressure` list; anything malformed (or an older server's
 * missing field) reads as no pressure, a bad start as an unknown one. */
export function pressureOf(raw: unknown): HostPressure[] {
  if (!Array.isArray(raw)) return [];
  const out: HostPressure[] = [];
  for (const item of raw) {
    const entry = obj(item);
    if (!entry || !isKind(entry.kind) || out.some((p) => p.kind === entry.kind)) continue;
    const since = num(entry.severe_since_ms);
    out.push({ kind: entry.kind, severeSinceMs: since !== null && since >= 0 ? since : null });
  }
  return out;
}

/** The choices one item offers: `until_clear` only with a known start. */
export function muteChoices(pressure: HostPressure): HostPressureMuteChoice[] {
  return pressure.severeSinceMs === null
    ? ["one_hour", "until_tomorrow_morning"]
    : ["until_clear", "one_hour", "until_tomorrow_morning"];
}

/** The next 09:00 local time strictly after `nowMs`'s day: tomorrow morning. */
export function tomorrowMorningMs(nowMs: number): number {
  const d = new Date(nowMs);
  d.setDate(d.getDate() + 1);
  d.setHours(9, 0, 0, 0);
  return d.getTime();
}

/** The mute for one rendered item, or null for a choice it does not offer. */
export function muteFor(
  node: string,
  pressure: HostPressure,
  choice: HostPressureMuteChoice,
  nowMs: number,
): HostPressureMute | null {
  if (!muteChoices(pressure).includes(choice)) return null;
  const policy: HostPressureMutePolicy =
    choice === "until_clear"
      ? { kind: "until_clear", severeSinceMs: pressure.severeSinceMs! }
      : { kind: "timed", untilMs: choice === "one_hour" ? nowMs + 3_600_000 : tomorrowMorningMs(nowMs) };
  return { node, kind: pressure.kind, policy };
}

/** Whether `mute` silences `pressure` on `node` at `nowMs`. */
function silences(mute: HostPressureMute, node: string, pressure: HostPressure, nowMs: number): boolean {
  if (mute.node !== node || mute.kind !== pressure.kind) return false;
  return mute.policy.kind === "until_clear"
    ? pressure.severeSinceMs === mute.policy.severeSinceMs
    : nowMs < mute.policy.untilMs;
}

export interface VisiblePressure {
  readonly node: string;
  readonly pressure: HostPressure;
}

/** The pressure items no mute silences, in node order. */
export function visiblePressures(
  nodes: readonly { readonly name: string; readonly pressure: readonly HostPressure[] }[],
  mutes: readonly HostPressureMute[],
  nowMs: number,
): VisiblePressure[] {
  const out: VisiblePressure[] = [];
  for (const node of nodes) {
    for (const pressure of node.pressure) {
      if (!mutes.some((m) => silences(m, node.name, pressure, nowMs))) out.push({ node: node.name, pressure });
    }
  }
  return out;
}

/** The mutes still able to silence something: a timed one before its end,
 * an `until_clear` one while its episode is still the node's current one. */
export function liveMutes(
  mutes: readonly HostPressureMute[],
  nodes: readonly { readonly name: string; readonly pressure: readonly HostPressure[] }[],
  nowMs: number,
): HostPressureMute[] {
  return mutes.filter((m) => {
    if (m.policy.kind === "timed") return nowMs < m.policy.untilMs;
    const node = nodes.find((n) => n.name === m.node);
    return node?.pressure.some((p) => silences(m, node.name, p, nowMs)) ?? false;
  });
}

// Kept in the browser, on this device only.

export const HOST_PRESSURE_MUTES_KEY = "spawn.hostPressure.mutes.v1";
const MUTES_KEEP = 64;

type KeyValueStore = Pick<Storage, "getItem" | "setItem">;

function muteOf(raw: unknown): HostPressureMute | null {
  const m = obj(raw);
  const policy = obj(m?.policy);
  if (!m || !policy || typeof m.node !== "string" || m.node === "" || !isKind(m.kind)) return null;
  if (policy.kind === "until_clear") {
    const since = num(policy.severeSinceMs);
    return since === null ? null : { node: m.node, kind: m.kind, policy: { kind: "until_clear", severeSinceMs: since } };
  }
  if (policy.kind === "timed") {
    const until = num(policy.untilMs);
    return until === null ? null : { node: m.node, kind: m.kind, policy: { kind: "timed", untilMs: until } };
  }
  return null;
}

export function readMutes(store: KeyValueStore | null): HostPressureMute[] {
  try {
    const raw = JSON.parse(store?.getItem(HOST_PRESSURE_MUTES_KEY) ?? "[]") as unknown;
    return Array.isArray(raw) ? raw.map(muteOf).filter((m): m is HostPressureMute => m !== null) : [];
  } catch {
    return [];
  }
}

export function writeMutes(store: KeyValueStore | null, mutes: readonly HostPressureMute[]): HostPressureMute[] {
  const next = mutes.slice(-MUTES_KEEP);
  try {
    store?.setItem(HOST_PRESSURE_MUTES_KEY, JSON.stringify(next));
  } catch {
    // Storage full or blocked: the mute holds for this page only.
  }
  return next;
}

// The heaviest agents on a node under memory pressure. Agents report their
// process tree's resident memory, not a CPU share, so CPU pressure names none.

export interface TopResourceOffender {
  readonly label: string;
  /** The agent's terminal address: the existing guarded
   * `POST /api/agents/<addr>/action` interrupt is how it is stopped. */
  readonly address: string;
  readonly pid: number;
  readonly rssBytes: number;
}

/** Up to `limit` live agents on `node`, heaviest resident memory first. Only
 * for a Linux node (where the host measures each agent's process tree) and
 * only for memory or CPU pressure; otherwise none. Local terminals belong to
 * the control plane, `<machine>/<t>` ones to the node of that name. */
export function topOffenders(
  node: { readonly name: string; readonly kind: string; readonly os: string | null },
  kind: HostPressureKind,
  agents: readonly DiscoveredTerminal[],
  limit = 3,
): TopResourceOffender[] {
  if (node.os?.toLowerCase() !== "linux" || kind !== "memory") return [];
  const out: TopResourceOffender[] = [];
  for (const agent of agents) {
    const onNode = agent.machine === null ? node.kind === "control-plane" : agent.machine === node.name;
    const rssKib = agent.telemetry?.total_rss_kib ?? 0;
    if (!onNode || agent.state.state !== "live" || agent.state.pid === null || rssKib <= 0) continue;
    out.push({
      label: agent.name ?? agent.agent ?? agent.address,
      address: agent.address,
      pid: agent.state.pid,
      rssBytes: rssKib * 1024,
    });
  }
  return out.sort((a, b) => b.rssBytes - a.rssBytes || a.address.localeCompare(b.address)).slice(0, Math.max(0, limit));
}
