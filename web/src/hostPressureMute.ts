// Host pressure episodes, device-local mutes, and top Linux memory offenders (#621).
import type { DiscoveredTerminal } from "./agent-runtime/types.ts";
import { readStoredJson, writeStoredJson, type KeyValueStore } from "./browserStorage.ts";
import { readObjectOrNull as obj, readOptionalNumber as num } from "./wire.ts";

export type HostPressureKind = "memory" | "cpu" | "disk";
const KINDS: readonly HostPressureKind[] = ["memory", "cpu", "disk"];

export interface HostPressure {
  readonly kind: HostPressureKind;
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
export type HostPressureMuteChoice = "until_clear" | "one_hour" | "until_tomorrow_morning";

const isKind = (v: unknown): v is HostPressureKind =>
  typeof v === "string" && (KINDS as readonly string[]).includes(v);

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

export const muteChoices = (p: HostPressure): HostPressureMuteChoice[] =>
  p.severeSinceMs === null
    ? ["one_hour", "until_tomorrow_morning"]
    : ["until_clear", "one_hour", "until_tomorrow_morning"];

export function tomorrowMorningMs(nowMs: number): number {
  const d = new Date(nowMs);
  d.setDate(d.getDate() + 1);
  d.setHours(9, 0, 0, 0);
  return d.getTime();
}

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
      : {
          kind: "timed",
          untilMs: choice === "one_hour" ? nowMs + 3_600_000 : tomorrowMorningMs(nowMs),
        };
  return { node, kind: pressure.kind, policy };
}

const silences = (
  mute: HostPressureMute,
  node: string,
  pressure: HostPressure,
  nowMs: number,
): boolean =>
  mute.node === node &&
  mute.kind === pressure.kind &&
  (mute.policy.kind === "until_clear"
    ? pressure.severeSinceMs === mute.policy.severeSinceMs
    : nowMs < mute.policy.untilMs);

export interface VisiblePressure {
  readonly node: string;
  readonly pressure: HostPressure;
}

export const visiblePressures = (
  nodes: readonly { readonly name: string; readonly pressure: readonly HostPressure[] }[],
  mutes: readonly HostPressureMute[],
  nowMs: number,
): VisiblePressure[] =>
  nodes.flatMap((node) =>
    node.pressure
      .filter((p) => !mutes.some((m) => silences(m, node.name, p, nowMs)))
      .map((pressure) => ({ node: node.name, pressure })),
  );

export const liveMutes = (
  mutes: readonly HostPressureMute[],
  nodes: readonly { readonly name: string; readonly pressure: readonly HostPressure[] }[],
  nowMs: number,
): HostPressureMute[] =>
  mutes.filter((m) =>
    m.policy.kind === "timed"
      ? nowMs < m.policy.untilMs
      : (nodes.find((n) => n.name === m.node)?.pressure.some((p) => silences(m, m.node, p, nowMs)) ??
          false),
  );

export const HOST_PRESSURE_MUTES_KEY = "spawn.hostPressure.mutes.v1";
const MUTES_KEEP = 64;

function muteOf(raw: unknown): HostPressureMute | null {
  const m = obj(raw);
  const policy = obj(m?.policy);
  if (!m || !policy || typeof m.node !== "string" || !m.node || !isKind(m.kind)) return null;
  const since = policy.kind === "until_clear" ? num(policy.severeSinceMs) : null;
  if (since !== null)
    return { node: m.node, kind: m.kind, policy: { kind: "until_clear", severeSinceMs: since } };
  const until = policy.kind === "timed" ? num(policy.untilMs) : null;
  return until !== null ? { node: m.node, kind: m.kind, policy: { kind: "timed", untilMs: until } } : null;
}

export function readMutes(store: KeyValueStore | null): HostPressureMute[] {
  const raw = readStoredJson(store, HOST_PRESSURE_MUTES_KEY, []);
  return Array.isArray(raw) ? raw.map(muteOf).filter((m): m is HostPressureMute => m !== null) : [];
}

export function writeMutes(
  store: KeyValueStore | null,
  mutes: readonly HostPressureMute[],
): HostPressureMute[] {
  const next = mutes.slice(-MUTES_KEEP);
  writeStoredJson(store, HOST_PRESSURE_MUTES_KEY, next);
  return next;
}

export interface TopResourceOffender {
  readonly label: string;
  readonly address: string;
  readonly pid: number;
  readonly rssBytes: number;
}

export function topOffenders(
  node: { readonly name: string; readonly kind: string; readonly os: string | null },
  kind: HostPressureKind,
  agents: readonly DiscoveredTerminal[],
  limit = 3,
): TopResourceOffender[] {
  if (node.os?.toLowerCase() !== "linux" || kind !== "memory") return [];
  return agents
    .flatMap((a): TopResourceOffender[] => {
      const onNode = a.machine === null ? node.kind === "control-plane" : a.machine === node.name;
      const rssKib = a.telemetry?.total_rss_kib ?? 0;
      if (!onNode || a.state.state !== "live" || a.state.pid === null || rssKib <= 0) return [];
      return [
        {
          label: a.name ?? a.agent ?? a.address,
          address: a.address,
          pid: a.state.pid,
          rssBytes: rssKib * 1024,
        },
      ];
    })
    .sort((a, b) => b.rssBytes - a.rssBytes || a.address.localeCompare(b.address))
    .slice(0, Math.max(0, limit));
}
